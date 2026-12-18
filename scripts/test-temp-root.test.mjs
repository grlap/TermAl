// Owns regression coverage for test-run containment and cleanup. Does not run
// Cargo or touch the user's historical temporary files.
import assert from "node:assert/strict";
import fs from "node:fs";
import { chmodSync, copyFileSync, mkdirSync, mkdtempSync, existsSync, readdirSync, readFileSync, rmSync, writeFileSync, utimesSync, symlinkSync } from "node:fs";
import { syncBuiltinESMExports } from "node:module";
import { execFile, execFileSync, spawnSync } from "node:child_process";
import { tmpdir } from "node:os";
import { basename, delimiter, dirname, join, posix as posixPath, resolve, win32 as win32Path } from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import test, { describe } from "node:test";
import {
  applyTestTempEnvironment,
  checkWindowsRepositoryFixtureDirectoryBudget,
  cleanupLauncherTestTemp,
  parseWindowsFixtureDirectoryBudget,
  prepareLauncherTestTemp,
  processMayBeAlive,
  runInTestTemp,
  sweepStaleTestRuns,
  testTempDirectory,
  WINDOWS_FIXTURE_DIRECTORY_BUDGET,
  wslDirectWin32EnvConflictError,
  wslWrapperUsesWindowsInterop,
} from "./test-temp-root.mjs";
import { isolatedGitEnvironment } from "./git-environment.mjs";
import { shortWindowsFixtureParent } from "./test-launcher-test-fixtures.mjs";
import { stageUsesDirectWin32Interop, windowsFixtureBudgetPlan, wslDirectWin32StageEnvConflict } from "./test-counts.mjs";

function sandbox(t) {
  const parent = join(tmpdir(), "termal", "tests");
  mkdirSync(parent, { recursive: true });
  const root = mkdtempSync(join(parent, "containment-contract-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  return root;
}

function child(userTemp, source) {
  return runInTestTemp(process.execPath, ["-e", source], {
    userTemp,
    report: () => {},
  });
}

for (const phase of ["initial", "revalidation"]) {
  test(`sweep tolerates a fixture disappearing during ${phase}`, async (t) => {
    const userTemp = sandbox(t);
    const root = join(userTemp, "termal", "tests");
    const fixture = join(root, "vanishing");
    mkdirSync(fixture, { recursive: true });
    utimesSync(fixture, new Date(0), new Date(0));
    const original = fs.lstatSync;
    let reads = 0;
    const mock = t.mock.method(fs, "lstatSync", (path, ...args) => {
      if (path === fixture && ++reads === (phase === "initial" ? 1 : 2)) {
        rmSync(fixture, { recursive: true });
      }
      return original(path, ...args);
    });
    syncBuiltinESMExports();
    try {
      assert.equal((await child(userTemp, "")).exitCode, 0);
      assert(!existsSync(fixture), "sweep must not recreate a vanished fixture");
      assert(reads > 0);
    } finally {
      mock.mock.restore();
      syncBuiltinESMExports();
    }
  });
}

test("stale plain fixture files share the removal cap and recent-file protection", (t) => {
  const root = sandbox(t);
  for (let index = 0; index < 65; index++) {
    const path = join(root, `file-${index}`);
    writeFileSync(path, "stale");
    utimesSync(path, new Date(0), new Date(0));
  }
  writeFileSync(join(root, "recent"), "keep");
  assert.equal(sweepStaleTestRuns(root).length, 64);
  assert.equal(readdirSync(root).length, 2);
  assert(existsSync(join(root, "recent")));
});

for (const phase of ["initial", "revalidation"]) {
  test(`sweep preserves non-ENOENT errors during ${phase}`, (t) => {
    const root = sandbox(t);
    const fixture = join(root, "denied");
    mkdirSync(fixture);
    utimesSync(fixture, new Date(0), new Date(0));
    const original = fs.lstatSync;
    const failure = Object.assign(new Error("injected permission failure"), { code: "EACCES" });
    let reads = 0;
    const mock = t.mock.method(fs, "lstatSync", (path, ...args) => {
      if (path === fixture && ++reads === (phase === "initial" ? 1 : 2)) throw failure;
      return original(path, ...args);
    });
    syncBuiltinESMExports();
    try {
      assert.throws(() => sweepStaleTestRuns(root), (error) => error === failure);
      assert(existsSync(fixture));
    } finally {
      mock.mock.restore();
      syncBuiltinESMExports();
    }
  });
}

test("wrapper evicts at most 64 stale cache entries without following links", async (t) => {
  const userTemp = sandbox(t);
  const cache = join(userTemp, "termal", "node-compile-cache");
  mkdirSync(cache, { recursive: true });
  for (let index = 0; index < 65; index++) {
    const path = join(cache, `stale-${index}`);
    if (index % 2) mkdirSync(path);
    else writeFileSync(path, "stale");
    utimesSync(path, new Date(0), new Date(0));
  }
  const outside = join(userTemp, "outside-cache");
  mkdirSync(outside);
  writeFileSync(join(outside, "evidence"), "keep");
  utimesSync(outside, new Date(0), new Date(0));
  symlinkSync(outside, join(cache, "linked"), process.platform === "win32" ? "junction" : "dir");
  writeFileSync(join(cache, "recent"), "keep");
  assert.equal((await child(userTemp, "")).exitCode, 0);
  assert.equal(readdirSync(cache).filter((name) => name.startsWith("stale-")).length, 1);
  assert(existsSync(join(cache, "recent")));
  assert(existsSync(join(outside, "evidence")));
});

test("wrapper sweeps stale unmarked fixture roots by location, preserving recent roots", async (t) => {
  const userTemp = sandbox(t);
  const root = join(userTemp, "termal", "tests");
  mkdirSync(root, { recursive: true });
  for (const name of ["legacy-fixture", "run-unmarked", "recent-fixture"]) {
    mkdirSync(join(root, name));
    writeFileSync(join(root, name, "evidence"), name);
  }
  for (const name of ["legacy-fixture", "run-unmarked"]) {
    utimesSync(join(root, name), new Date(0), new Date(0));
  }
  const result = await child(userTemp, "");
  assert.equal(result.exitCode, 0);
  assert.deepEqual(readdirSync(root), ["recent-fixture"]);
});

test("unmarked fixture sweeping shares the 64-removal bound and rejects links", (t) => {
  const userTemp = sandbox(t);
  const root = join(userTemp, "termal", "tests");
  const outside = join(userTemp, "outside");
  mkdirSync(root, { recursive: true });
  mkdirSync(outside);
  writeFileSync(join(outside, "evidence"), "keep");
  utimesSync(outside, new Date(0), new Date(0));
  symlinkSync(outside, join(root, "linked-fixture"), process.platform === "win32" ? "junction" : "dir");
  for (let index = 0; index < 65; index++) {
    const path = join(root, `fixture-${index}`);
    mkdirSync(path);
    utimesSync(path, new Date(0), new Date(0));
  }
  assert.equal(sweepStaleTestRuns(root).length, 64);
  assert.equal(readdirSync(root).length, 2);
  assert(existsSync(join(outside, "evidence")));
});

test("compile cache is product-contained, persistent and reused across child runs", async (t) => {
  const userTemp = sandbox(t);
  const cache = join(userTemp, "termal", "node-compile-cache");
  const first = await child(userTemp, `
    const assert = require('node:assert/strict');
    const fs = require('node:fs');
    const path = require('node:path');
    assert.equal(process.env.NODE_COMPILE_CACHE, ${JSON.stringify(cache)});
    fs.writeFileSync(path.join(process.env.NODE_COMPILE_CACHE, 'reuse-proof'), 'cache');
  `);
  assert.equal(first.exitCode, 0);
  const second = await child(userTemp, `
    const assert = require('node:assert/strict');
    const fs = require('node:fs');
    const path = require('node:path');
    assert.equal(process.env.NODE_COMPILE_CACHE, ${JSON.stringify(cache)});
    assert.equal(fs.readFileSync(path.join(process.env.NODE_COMPILE_CACHE, 'reuse-proof'), 'utf8'), 'cache');
  `);
  assert.equal(second.exitCode, 0);
  assert(existsSync(cache));
  assert(!existsSync(first.runRoot));
  assert(!existsSync(second.runRoot));
});

test("linked persistent compile cache is rejected before a child starts", async (t) => {
  const userTemp = sandbox(t);
  const product = join(userTemp, "termal");
  const outside = join(userTemp, "outside-cache");
  mkdirSync(product);
  mkdirSync(outside);
  symlinkSync(outside, join(product, "node-compile-cache"), process.platform === "win32" ? "junction" : "dir");
  await assert.rejects(child(userTemp, ""), /not a plain directory/);
  assert.deepEqual(readdirSync(outside), []);
});

test("a passing child can leave a file in its private run root", async (t) => {
  const userTemp = sandbox(t);
  const result = await child(userTemp, `
    const fs = require('node:fs');
    const path = require('node:path');
    const scratch = path.join(process.env.TEMP, 'child-scratch');
    fs.mkdirSync(scratch);
    fs.writeFileSync(path.join(scratch, 'leftover.data'), 'evidence');
  `);
  assert.equal(result.exitCode, 0);
  assert.equal(existsSync(result.runRoot), false);
});

test("green children receive one contained root which is removed after exit", async (t) => {
  const userTemp = sandbox(t);
  const result = await child(userTemp, `
    const fs = require('node:fs');
    const path = require('node:path');
    const assert = require('node:assert/strict');
    assert.equal(process.env.TEMP, process.env.TMP);
    assert.equal(process.env.TMP, process.env.TMPDIR);
    assert.equal(process.env.TEMP, process.env.TERMAL_TEST_RUN_ROOT);
    assert.equal(path.dirname(process.env.TEMP), path.join(process.env.TERMAL_TEST_USER_TEMP, 'termal', 'tests'));
    const fixture = path.join(process.env.TEMP, 'termal-test-state-child');
    fs.mkdirSync(fixture);
    fs.rmSync(fixture, { recursive: true });
  `);
  assert.equal(result.exitCode, 0);
  assert.equal(existsSync(result.runRoot), false);
});

test("failed runs retain evidence and preserve the child's exit code", async (t) => {
  const result = await child(sandbox(t), `
    require('node:fs').writeFileSync(require('node:path').join(process.env.TEMP, 'evidence'), 'kept');
    process.exit(23);
  `);
  assert.equal(result.exitCode, 23);
  assert.equal(existsSync(join(result.runRoot, "evidence")), true);
});

test("changes outside the private run root leave the command result and outside files alone", async (t) => {
  const userTemp = sandbox(t);
  writeFileSync(join(userTemp, "termal-old"), "old");
  const result = await child(userTemp, `
    const fs = require('node:fs');
    const path = require('node:path');
    fs.writeFileSync(path.join(process.env.TERMAL_TEST_USER_TEMP, 'termal-new'), 'new');
    fs.writeFileSync(path.join(process.env.TERMAL_TEST_USER_TEMP, 'codenav-concurrent'), 'other');
  `);
  assert.equal(result.exitCode, 0);
  assert.equal(existsSync(result.runRoot), false);
  assert.equal(fs.readFileSync(join(userTemp, "termal-old"), "utf8"), "old");
  assert.equal(fs.readFileSync(join(userTemp, "termal-new"), "utf8"), "new");
  assert.equal(fs.readFileSync(join(userTemp, "codenav-concurrent"), "utf8"), "other");
});

test("unrecognized stale marker shapes never block a child or get deleted", async (t) => {
  const userTemp = sandbox(t);
  const root = join(userTemp, "termal", "tests");
  mkdirSync(root, { recursive: true });
  const invalid = [null, 7, "text", [], { version: 2, pid: 2147483647 },
    { version: 1, pid: "2147483647" }, { version: 1, pid: 2147483647, childPid: 0 }];
  for (const [index, value] of invalid.entries()) {
    const path = join(root, `run-invalid-${index}`);
    mkdirSync(path);
    const marker = join(path, ".termal-test-run");
    writeFileSync(marker, JSON.stringify(value));
    utimesSync(marker, new Date(0), new Date(0));
  }
  const result = await child(userTemp, "");
  assert.equal(result.exitCode, 0);
  assert.equal(readdirSync(root).length, invalid.length);
});

test("manual run roots use the same direct run-* and no-traversal contract as Rust", (t) => {
  const userTemp = sandbox(t);
  const root = join(userTemp, "termal", "tests");
  const moduleUrl = new URL("./test-temp-root.mjs", import.meta.url).href;
  for (const runRoot of ["", join(root, "arbitrary"), `${root}/run-child/../run-other`]) {
    const result = spawnSync(process.execPath, ["--input-type=module", "-e", `
      import { testTempDirectory } from ${JSON.stringify(moduleUrl)};
      testTempDirectory();
    `], {
      env: { ...process.env, TERMAL_TEST_USER_TEMP: userTemp, TERMAL_TEST_RUN_ROOT: runRoot },
      encoding: "utf8", windowsHide: true,
    });
    assert.equal(result.error, undefined);
    assert.notEqual(result.status, 0, `accepted invalid root ${runRoot}`);
    assert.match(result.stderr, /direct run-\* child|parent traversal/);
  }
});

test("manual user-temp aliases stay lexical while parent traversal is rejected", (t) => {
  const userTemp = sandbox(t);
  const alias = join(userTemp, "alias");
  const actual = join(userTemp, "actual");
  mkdirSync(actual);
  symlinkSync(actual, alias, process.platform === "win32" ? "junction" : "dir");
  const moduleUrl = new URL("./test-temp-root.mjs", import.meta.url).href;
  for (const temp of [alias, `${actual}/../actual`, ""]) {
    const env = { ...process.env, TERMAL_TEST_USER_TEMP: temp };
    delete env.TERMAL_TEST_RUN_ROOT;
    const result = spawnSync(process.execPath, ["--input-type=module", "-e", `
      import { testTempDirectory } from ${JSON.stringify(moduleUrl)};
      console.log(testTempDirectory());
    `], { env, encoding: "utf8", windowsHide: true });
    assert.equal(result.error, undefined);
    if (temp === alias) {
      assert.equal(result.status, 0, result.stderr);
      assert.equal(result.stdout.trim(), join(alias, "termal", "tests"));
    } else {
      assert.notEqual(result.status, 0);
      assert.match(result.stderr, /parent traversal|must be absolute/);
    }
  }
});

test("a failed removal reports the OS error without retry or changing the exit code", async (t) => {
  const userTemp = sandbox(t);
  const originalRemove = fs.rmSync;
  let removals = 0;
  const mock = t.mock.method(fs, "rmSync", () => {
    removals += 1;
    throw Object.assign(new Error("injected removal failure"), { code: "EBUSY", errno: -16 });
  });
  syncBuiltinESMExports();
  try {
    const messages = [];
    const result = await runInTestTemp(process.execPath, ["-e", ""], {
      userTemp, report: (message) => messages.push(message),
    });
    assert.equal(result.exitCode, 0);
    assert.equal(removals, 1);
    assert.equal(existsSync(result.runRoot), true);
    const report = messages.join("\n");
    assert.match(report, /EBUSY/);
    assert.match(report, /-16/);
    assert(report.includes(result.runRoot));
  } finally {
    mock.mock.restore();
    fs.rmSync = originalRemove;
    syncBuiltinESMExports();
  }
});

test("sweep removes stale dead marked runs, leaving recent directories", (t) => {
  const userTemp = sandbox(t);
  const root = join(userTemp, "termal", "tests");
  mkdirSync(root, { recursive: true });
  for (const name of ["run-old", "run-recent", "unowned"]) {
    mkdirSync(join(root, name));
  }
  for (const name of ["run-old", "run-recent"]) {
    writeFileSync(join(root, name, ".termal-test-run"), JSON.stringify({ version: 1, pid: 2147483647 }));
  }
  const old = new Date(Date.now() - 3 * 24 * 60 * 60 * 1000);
  utimesSync(join(root, "run-old", ".termal-test-run"), old, old);
  assert.deepEqual(sweepStaleTestRuns(root), [join(root, "run-old")]);
  assert.deepEqual(readdirSync(root).sort(), ["run-recent", "unowned"]);
});

test("sweep never traverses a linked run directory", (t) => {
  const userTemp = sandbox(t);
  const root = join(userTemp, "termal", "tests");
  const outside = join(userTemp, "external-data");
  mkdirSync(root, { recursive: true });
  mkdirSync(outside);
  writeFileSync(join(outside, ".termal-test-run"), JSON.stringify({ version: 1, pid: 2147483647 }));
  const old = new Date(0);
  utimesSync(join(outside, ".termal-test-run"), old, old);
  symlinkSync(outside, join(root, "run-linked"), process.platform === "win32" ? "junction" : "dir");
  assert.deepEqual(sweepStaleTestRuns(root), []);
  assert.equal(existsSync(join(outside, ".termal-test-run")), true);
});

test("sweep preserves old runs whose owner is still alive", (t) => {
  const userTemp = sandbox(t);
  const root = join(userTemp, "termal", "tests");
  const active = join(root, "run-active");
  mkdirSync(active, { recursive: true });
  const marker = join(active, ".termal-test-run");
  writeFileSync(marker, JSON.stringify({ version: 1, pid: process.pid }));
  utimesSync(marker, new Date(0), new Date(0));
  utimesSync(active, new Date(0), new Date(0));
  assert.deepEqual(sweepStaleTestRuns(root), []);
  assert.equal(existsSync(active), true);
});

test("sweep is bounded to 64 dead runs per invocation", (t) => {
  const userTemp = sandbox(t);
  const root = join(userTemp, "termal", "tests");
  mkdirSync(root, { recursive: true });
  for (let index = 0; index < 65; index++) {
    const path = join(root, `run-${index}`);
    mkdirSync(path);
    const marker = join(path, ".termal-test-run");
    writeFileSync(marker, JSON.stringify({ version: 1, pid: 2147483647 }));
    utimesSync(marker, new Date(0), new Date(0));
  }
  assert.equal(sweepStaleTestRuns(root).length, 64);
  assert.equal(readdirSync(root).length, 1);
});

test("cleanup path replacement is reported rather than deleted or retried", async (t) => {
  const userTemp = sandbox(t);
  const messages = [];
  const result = await runInTestTemp(process.execPath, ["-e", `
    const fs = require('node:fs');
    fs.rmSync(process.env.TERMAL_TEST_RUN_ROOT, { recursive: true });
    fs.writeFileSync(process.env.TERMAL_TEST_RUN_ROOT, 'replacement evidence');
  `], { userTemp, report: (message) => messages.push(message) });
  assert.equal(result.exitCode, 0);
  assert.match(messages.join("\n"), /not a plain directory/);
  assert.equal(fs.readFileSync(result.runRoot, "utf8"), "replacement evidence");
});

test("a linked product root is rejected before spawning a child", async (t) => {
  const userTemp = sandbox(t);
  const outside = join(userTemp, "external-data");
  mkdirSync(outside);
  symlinkSync(outside, join(userTemp, "termal"), process.platform === "win32" ? "junction" : "dir");
  await assert.rejects(child(userTemp, ""), /symbolic|link/i);
  assert.deepEqual(readdirSync(outside), []);
});

test("spawn errors retain the run directory and report the failing executable", async (t) => {
  const userTemp = sandbox(t);
  await assert.rejects(runInTestTemp(join(userTemp, "absent-executable"), [], {
    userTemp,
    report: () => {},
  }), /absent-executable/);
  assert.equal(readdirSync(join(userTemp, "termal", "tests")).length, 1);
});

const repoScriptsDir = dirname(fileURLToPath(import.meta.url));

function resolvePosixShell() {
  if (process.platform !== "win32") return "/bin/sh";
  if (process.env.TERMAL_TEST_GIT_BASH) return process.env.TERMAL_TEST_GIT_BASH;
  const candidates = [
    process.env.ProgramFiles ? join(process.env.ProgramFiles, "Git", "bin", "bash.exe") : null,
    "C:\\Program Files\\Git\\bin\\bash.exe",
    "C:\\Program Files (x86)\\Git\\bin\\bash.exe",
  ].filter(Boolean);
  for (const candidate of candidates) {
    if (existsSync(candidate)) return candidate;
  }
  throw new Error("Git Bash not found; set TERMAL_TEST_GIT_BASH to bash.exe");
}

const rustWrapperRepoRoomBytes = Buffer.byteLength("\\wXXXXXX\\r\\.tmp", "utf8");
const rustWrapperNestedTempRoomBytes = Buffer.byteLength("\\wXXXXXX\\t\\termal\\tests\\run-XXXXXX", "utf8");
const rustWrapperTempRunSuffixBytes = Buffer.byteLength("\\termal\\tests\\run-XXXXXX", "utf8");

function stripWinVerbatim(path) {
  if (path.startsWith("\\\\?\\UNC\\")) return `\\\\${path.slice(8)}`;
  return path.startsWith("\\\\?\\") ? path.slice(4) : path;
}

function canonicalPlainDirForLayout(path) {
  try {
    const meta = fs.lstatSync(path);
    if (meta.isSymbolicLink() || !meta.isDirectory()) return undefined;
    return stripWinVerbatim(fs.realpathSync.native(path));
  } catch {
    return undefined;
  }
}

function canonicalValidDirForLayout(path) {
  try {
    if (!fs.statSync(path).isDirectory()) return undefined;
    return stripWinVerbatim(fs.realpathSync.native(path));
  } catch {
    return undefined;
  }
}

// Picks a Windows wrapper fixture layout that fits both `<repoDir>\.tmp <= 67 B`
// and `<tempDir>\termal\tests\run-XXXXXX <= 67 B` whenever the enclosing launcher
// setup fits (including a 36-byte common checkout with 41 B `.tmp`, 43 B default
// user temp, and 67 B launcher run root). Uses a nested private `<root>\t` when
// a <= 33 B parent is available, and separates the private fixture checkout from
// the validated short outer user-temp base otherwise.
function resolveRustWrapperWindowsLayout({
  testTemp = testTempDirectory(),
  commonRepoTmp,
  envUserTemp = process.env.TERMAL_TEST_USER_TEMP,
  budget = WINDOWS_FIXTURE_DIRECTORY_BUDGET,
  pathApi = win32Path,
  resolvePlainDir = canonicalPlainDirForLayout,
  resolveValidDir = canonicalValidDirForLayout,
  selectShortParent = (roomBytes) => shortWindowsFixtureParent(roomBytes, { testTemp, commonRepoTmp, budget }),
} = {}) {
  const nestedBase = selectShortParent(rustWrapperNestedTempRoomBytes);
  const nestedCanonical = resolvePlainDir(nestedBase);
  if (
    nestedCanonical !== undefined &&
    Buffer.byteLength(nestedCanonical, "utf8") + rustWrapperNestedTempRoomBytes <= budget
  ) {
    return {
      fixtureBase: nestedBase,
      sharedTempBase: undefined,
      canonicalFixtureBase: nestedCanonical,
      canonicalTempBase: undefined,
    };
  }
  const fixtureBase = selectShortParent(rustWrapperRepoRoomBytes);
  const canonicalFixtureBase = resolvePlainDir(fixtureBase);
  const productTestsDir = pathApi.basename(testTemp).startsWith("run-")
    ? pathApi.dirname(testTemp)
    : testTemp;
  const outerProductDir = pathApi.basename(productTestsDir) === "tests"
    ? pathApi.dirname(productTestsDir)
    : undefined;
  const outerUserTemp = outerProductDir && pathApi.basename(outerProductDir) === "termal"
    ? pathApi.dirname(outerProductDir)
    : undefined;
  const tempCandidates = [outerUserTemp, envUserTemp, commonRepoTmp, fixtureBase].filter(Boolean);
  let sharedTempBase;
  let canonicalTempBase;
  for (const candidate of tempCandidates) {
    const canonical = resolveValidDir(candidate);
    if (
      canonical !== undefined &&
      Buffer.byteLength(canonical, "utf8") + rustWrapperTempRunSuffixBytes <= budget
    ) {
      sharedTempBase = candidate;
      canonicalTempBase = canonical;
      break;
    }
  }
  return { fixtureBase, sharedTempBase, canonicalFixtureBase, canonicalTempBase };
}

const rustWrapperPrivateSharedBaseRoomBytes =
  Buffer.byteLength("\\sXXXXXX", "utf8") + rustWrapperTempRunSuffixBytes;

function resolveSplitCleanupTestBase({
  platform = process.platform,
  testTemp = testTempDirectory(),
  commonRepoTmp,
  envUserTemp = process.env.TERMAL_TEST_USER_TEMP,
  budget = WINDOWS_FIXTURE_DIRECTORY_BUDGET,
  pathApi = win32Path,
  resolvePlainDir = canonicalPlainDirForLayout,
  resolveValidDir = canonicalValidDirForLayout,
  selectShortParent = (roomBytes) => shortWindowsFixtureParent(roomBytes, { testTemp, commonRepoTmp, budget }),
} = {}) {
  if (platform !== "win32") {
    return { usePrivateSandbox: true, privateParent: undefined, sharedTempBase: undefined };
  }
  const privateParent = selectShortParent(rustWrapperPrivateSharedBaseRoomBytes);
  const canonicalPrivateParent = resolvePlainDir(privateParent);
  if (
    canonicalPrivateParent !== undefined &&
    Buffer.byteLength(canonicalPrivateParent, "utf8") + rustWrapperPrivateSharedBaseRoomBytes <= budget
  ) {
    return {
      usePrivateSandbox: false,
      privateParent,
      canonicalPrivateParent,
      sharedTempBase: undefined,
    };
  }
  const winLayout = resolveRustWrapperWindowsLayout({
    testTemp,
    commonRepoTmp,
    envUserTemp,
    budget,
    pathApi,
    resolvePlainDir,
    resolveValidDir,
    selectShortParent,
  });
  return {
    usePrivateSandbox: false,
    privateParent: undefined,
    sharedTempBase: winLayout.sharedTempBase,
    canonicalTempBase: winLayout.canonicalTempBase,
  };
}

const cargoStubReceiptPrelude = [
  "(() => {",
  "  const receiptPath = process.env.TERMAL_TEST_FIXTURE_RUN_RECEIPT;",
  "  const runRoot = process.env.TERMAL_TEST_RUN_ROOT;",
  "  if (!receiptPath || !runRoot) return;",
  "  const stubFs = require('node:fs');",
  "  const stubPath = require('node:path');",
  "  const testsDir = stubPath.dirname(runRoot);",
  "  const productDir = stubPath.dirname(testsDir);",
  "  const userTemp = stubPath.dirname(productDir);",
  "  if (!stubPath.basename(runRoot).startsWith('run-') ||",
  "      stubPath.basename(testsDir) !== 'tests' ||",
  "      stubPath.basename(productDir) !== 'termal') return;",
  "  const userMeta = stubFs.statSync(userTemp, { bigint: true });",
  "  const productMeta = stubFs.lstatSync(productDir, { bigint: true });",
  "  const testsMeta = stubFs.lstatSync(testsDir, { bigint: true });",
  "  const runMeta = stubFs.lstatSync(runRoot, { bigint: true });",
  "  if (!userMeta.isDirectory() ||",
  "      productMeta.isSymbolicLink() || !productMeta.isDirectory() ||",
  "      testsMeta.isSymbolicLink() || !testsMeta.isDirectory() ||",
  "      runMeta.isSymbolicLink() || !runMeta.isDirectory()) return;",
  "  const markerPath = stubPath.join(runRoot, '.termal-test-run');",
  "  const markerMeta = stubFs.lstatSync(markerPath, { bigint: true });",
  "  if (markerMeta.isSymbolicLink() || !markerMeta.isFile()) return;",
  "  stubFs.writeFileSync(receiptPath, JSON.stringify({",
  "    version: 1,",
  "    runRoot,",
  "    wrapperPid: process.ppid,",
  "    childPid: process.pid,",
  "    markerDev: markerMeta.dev.toString(),",
  "    markerIno: markerMeta.ino.toString(),",
  "    verifiedPaths: [",
  "      { path: userTemp, dev: userMeta.dev.toString(), ino: userMeta.ino.toString(), allowAlias: true },",
  "      { path: productDir, dev: productMeta.dev.toString(), ino: productMeta.ino.toString(), allowAlias: false },",
  "      { path: testsDir, dev: testsMeta.dev.toString(), ino: testsMeta.ino.toString(), allowAlias: false },",
  "      { path: runRoot, dev: runMeta.dev.toString(), ino: runMeta.ino.toString(), allowAlias: false },",
  "    ],",
  "  }), { flag: 'wx' });",
  "})();",
].join("\n");

function buildCargoStubSource(body) {
  return `${cargoStubReceiptPrelude}\n${body}\n`;
}

function isPositiveIntegerPid(value) {
  return Number.isSafeInteger(value) && value > 0;
}

function isUnsignedDecimal(value) {
  return typeof value === "string" && /^\d+$/u.test(value);
}

function parseOwnedRetainedRunProof(raw) {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return undefined;
  if (raw.version !== 1 || typeof raw.runRoot !== "string" || !raw.runRoot) return undefined;
  if (!isPositiveIntegerPid(raw.wrapperPid) || !isPositiveIntegerPid(raw.childPid)) return undefined;
  if (!isUnsignedDecimal(raw.markerDev) || !isUnsignedDecimal(raw.markerIno)) return undefined;
  if (!Array.isArray(raw.verifiedPaths) || raw.verifiedPaths.length !== 4) return undefined;
  const expectedAliases = [true, false, false, false];
  const verifiedPaths = [];
  for (let index = 0; index < raw.verifiedPaths.length; index += 1) {
    const entry = raw.verifiedPaths[index];
    if (!entry || typeof entry !== "object" || Array.isArray(entry) ||
        typeof entry.path !== "string" || !entry.path ||
        !isUnsignedDecimal(entry.dev) || !isUnsignedDecimal(entry.ino) ||
        entry.allowAlias !== expectedAliases[index]) {
      return undefined;
    }
    verifiedPaths.push({
      path: entry.path,
      dev: BigInt(entry.dev),
      ino: BigInt(entry.ino),
      allowAlias: entry.allowAlias,
    });
  }
  if (verifiedPaths[3].path !== raw.runRoot) return undefined;
  return {
    version: 1,
    runRoot: raw.runRoot,
    wrapperPid: raw.wrapperPid,
    childPid: raw.childPid,
    markerDev: BigInt(raw.markerDev),
    markerIno: BigInt(raw.markerIno),
    verifiedPaths,
  };
}

function collectOwnedRetainedRun(receiptPath, status, targetList) {
  // Only failed invocations (`status !== 0`, including `null` when signalled)
  // retain a run root; never infer ownership from stdout or stderr.
  if (status === 0 || typeof receiptPath !== "string" || !receiptPath) return false;
  let parsed;
  try {
    const meta = fs.lstatSync(receiptPath);
    if (meta.isSymbolicLink() || !meta.isFile() || meta.size > 8192) return false;
    parsed = parseOwnedRetainedRunProof(JSON.parse(readFileSync(receiptPath, "utf8")));
  } catch {
    return false;
  }
  if (!parsed) return false;
  targetList.push(parsed);
  return true;
}

function removeOwnedRetainedRunRoot(proof, tempBase) {
  try {
    if (!proof || typeof proof !== "object" || typeof tempBase !== "string" || !tempBase) return false;
    const validated = typeof proof.markerDev === "bigint"
      ? proof
      : parseOwnedRetainedRunProof(proof);
    if (!validated) return false;
    if (processMayBeAlive(validated.wrapperPid) || processMayBeAlive(validated.childPid)) {
      return false;
    }
    const expectedUserTemp = resolve(tempBase);
    const expectedProductDir = join(expectedUserTemp, "termal");
    const expectedTestsDir = join(expectedProductDir, "tests");
    const userMeta = fs.statSync(expectedUserTemp, { bigint: true });
    const productMeta = fs.lstatSync(expectedProductDir, { bigint: true });
    const testsMeta = fs.lstatSync(expectedTestsDir, { bigint: true });
    if (!userMeta.isDirectory() ||
        productMeta.isSymbolicLink() || !productMeta.isDirectory() ||
        testsMeta.isSymbolicLink() || !testsMeta.isDirectory()) {
      return false;
    }
    if (userMeta.dev !== validated.verifiedPaths[0].dev ||
        userMeta.ino !== validated.verifiedPaths[0].ino ||
        productMeta.dev !== validated.verifiedPaths[1].dev ||
        productMeta.ino !== validated.verifiedPaths[1].ino ||
        testsMeta.dev !== validated.verifiedPaths[2].dev ||
        testsMeta.ino !== validated.verifiedPaths[2].ino) {
      return false;
    }
    const runMeta = fs.lstatSync(validated.runRoot, { bigint: true });
    if (runMeta.isSymbolicLink() || !runMeta.isDirectory() ||
        runMeta.dev !== validated.verifiedPaths[3].dev ||
        runMeta.ino !== validated.verifiedPaths[3].ino) {
      return false;
    }
    const canonicalExpectedTests = stripWinVerbatim(fs.realpathSync.native(expectedTestsDir));
    const canonicalRetained = stripWinVerbatim(fs.realpathSync.native(validated.runRoot));
    if (dirname(canonicalRetained) !== canonicalExpectedTests) return false;
    if (!basename(canonicalRetained).startsWith("run-")) return false;
    const markerPath = join(validated.runRoot, ".termal-test-run");
    const markerMeta = fs.lstatSync(markerPath, { bigint: true });
    if (markerMeta.isSymbolicLink() || !markerMeta.isFile() || markerMeta.size > 1024 ||
        markerMeta.dev !== validated.markerDev || markerMeta.ino !== validated.markerIno) {
      return false;
    }
    const marker = JSON.parse(readFileSync(markerPath, "utf8"));
    if (!marker || typeof marker !== "object" || Array.isArray(marker) ||
        marker.version !== 1 ||
        marker.pid !== validated.wrapperPid ||
        marker.childPid !== validated.childPid ||
        processMayBeAlive(marker.pid) ||
        processMayBeAlive(marker.childPid)) {
      return false;
    }
    const cleanup = cleanupLauncherTestTemp(
      { runRoot: validated.runRoot, ownedRunRoot: true, verifiedPaths: validated.verifiedPaths },
      { removeRunRoot: true },
    );
    return Boolean(cleanup.removed && !cleanup.error);
  } catch {
    return false;
  }
}

function createRustWrapperFixture(t, { sharedTempBaseOverride } = {}) {
  const useShortWindowsLayout = process.platform === "win32";
  const winLayout = useShortWindowsLayout ? resolveRustWrapperWindowsLayout() : undefined;
  const fixtureBase = useShortWindowsLayout ? winLayout.fixtureBase : testTempDirectory();
  const sharedTempBase = sharedTempBaseOverride ?? (useShortWindowsLayout ? winLayout.sharedTempBase : undefined);
  const root = mkdtempSync(join(fixtureBase, useShortWindowsLayout ? "w" : "rust-wrapper-"));
  const receiptsDir = join(root, "q");
  mkdirSync(receiptsDir, { recursive: true });
  let invocationSeq = 0;
  const ownedRetainedRuns = [];
  const cleanupOwnedRetainedRuns = () => {
    for (const retainedRun of ownedRetainedRuns) {
      if (sharedTempBase) removeOwnedRetainedRunRoot(retainedRun, sharedTempBase);
    }
    ownedRetainedRuns.length = 0;
  };
  t.after(() => {
    cleanupOwnedRetainedRuns();
    rmSync(root, { recursive: true, force: true });
  });
  const repoDir = join(root, useShortWindowsLayout ? "r" : "repo");
  const scriptsDir = join(repoDir, "scripts");
  const tempDir = sharedTempBase ?? join(root, useShortWindowsLayout ? "t" : "temp");
  const shimDir = join(root, useShortWindowsLayout ? "b" : "bin");
  if (useShortWindowsLayout) {
    const canonicalRoot = stripWinVerbatim(fs.realpathSync.native(root));
    const canonicalTemp = sharedTempBase
      ? stripWinVerbatim(fs.realpathSync.native(sharedTempBase))
      : `${canonicalRoot}\\t`;
    assert.ok(
      Buffer.byteLength(`${canonicalRoot}\\r\\.tmp`, "utf8") <= WINDOWS_FIXTURE_DIRECTORY_BUDGET,
      `Windows wrapper fixture repo root exceeds 67 B: ${canonicalRoot}\\r\\.tmp`,
    );
    assert.ok(
      Buffer.byteLength(`${canonicalTemp}\\termal\\tests\\run-XXXXXX`, "utf8") <= WINDOWS_FIXTURE_DIRECTORY_BUDGET,
      `Windows wrapper fixture temp root exceeds 67 B: ${canonicalTemp}\\termal\\tests\\run-XXXXXX`,
    );
  }
  mkdirSync(scriptsDir, { recursive: true });
  if (!sharedTempBase) mkdirSync(tempDir, { recursive: true });
  mkdirSync(shimDir, { recursive: true });
  for (const file of ["test-rust.sh", "test-temp-root.mjs", "windows-fixture-directory-budget.json", "git-environment.mjs"]) {
    const dst = join(scriptsDir, file);
    copyFileSync(join(repoScriptsDir, file), dst);
    if (process.platform !== "win32" && file.endsWith(".sh")) chmodSync(dst, 0o755);
  }
  const writeCargoStub = (body) => {
    writeFileSync(join(repoDir, "test"), buildCargoStubSource(body));
  };
  writeCargoStub(
    'console.log("STUB_RUST_TEST_THREADS=" + (process.env.RUST_TEST_THREADS ?? ""));\n' +
      'console.log("STUB_ARGS=" + JSON.stringify(process.argv.slice(2)));',
  );
  const nextReceiptPath = () => join(receiptsDir, `inv-${++invocationSeq}.json`);
  return {
    root,
    repoDir,
    tempDir,
    shimDir,
    cleanupOwnedRetainedRuns,
    writeCargoStub,
    writeShim(name, body) {
      const shimPath = join(shimDir, name);
      writeFileSync(shimPath, `#!/bin/sh\n${body}\n`);
      if (process.platform !== "win32") chmodSync(shimPath, 0o755);
    },
    run({ preCommand = "", extraEnv = {}, args = [], sourceViaUlimitMock = false } = {}) {
      const shell = resolvePosixShell();
      const usesSharedTemp = Boolean(sharedTempBase) &&
        extraEnv.TERMAL_TEST_USER_TEMP === undefined &&
        extraEnv.TERMAL_TEST_RUN_ROOT === undefined;
      const receiptPath = usesSharedTemp ? nextReceiptPath() : undefined;
      const env = { ...process.env };
      delete env.TERMAL_TEST_THREADS;
      delete env.RUST_TEST_THREADS;
      delete env.TERMAL_TEST_FD_LIMIT;
      delete env.TERMAL_TEST_RUN_ROOT;
      delete env.TERMAL_TEST_FIXTURE_RUN_RECEIPT;
      env.TERMAL_TEST_SHIM_DIR = shimDir;
      env.TERMAL_TEST_CARGO = process.execPath;
      env.TERMAL_TEST_USER_TEMP = tempDir;
      if (receiptPath) env.TERMAL_TEST_FIXTURE_RUN_RECEIPT = receiptPath;
      for (const [key, value] of Object.entries(extraEnv)) {
        if (value === undefined) delete env[key];
        else env[key] = value;
      }
      const invoke = sourceViaUlimitMock
        ? '. "$0" "$@"'
        : 'exec sh scripts/test-rust.sh "$@"';
      const script = [
        'shim_posix=$(CDPATH= cd "$TERMAL_TEST_SHIM_DIR" && pwd)',
        'PATH="$shim_posix:$PATH"',
        'export PATH',
        preCommand,
        invoke,
      ].filter(Boolean).join("; ");
      const shellArgs = ["-c", script, sourceViaUlimitMock ? "scripts/test-rust.sh" : "wrapper-test", ...args];
      const result = spawnSync(shell, shellArgs, { cwd: repoDir, env, encoding: "utf8" });
      if (sharedTempBase && receiptPath) {
        collectOwnedRetainedRun(receiptPath, result.status, ownedRetainedRuns);
      }
      return result;
    },
    async runAsync({ preCommand = "", extraEnv = {}, args = [], sourceViaUlimitMock = false } = {}) {
      const shell = resolvePosixShell();
      const usesSharedTemp = Boolean(sharedTempBase) &&
        extraEnv.TERMAL_TEST_USER_TEMP === undefined &&
        extraEnv.TERMAL_TEST_RUN_ROOT === undefined;
      const receiptPath = usesSharedTemp ? nextReceiptPath() : undefined;
      const env = { ...process.env };
      delete env.TERMAL_TEST_THREADS;
      delete env.RUST_TEST_THREADS;
      delete env.TERMAL_TEST_FD_LIMIT;
      delete env.TERMAL_TEST_RUN_ROOT;
      delete env.TERMAL_TEST_FIXTURE_RUN_RECEIPT;
      env.TERMAL_TEST_SHIM_DIR = shimDir;
      env.TERMAL_TEST_CARGO = process.execPath;
      env.TERMAL_TEST_USER_TEMP = tempDir;
      if (receiptPath) env.TERMAL_TEST_FIXTURE_RUN_RECEIPT = receiptPath;
      for (const [key, value] of Object.entries(extraEnv)) {
        if (value === undefined) delete env[key];
        else env[key] = value;
      }
      const invoke = sourceViaUlimitMock
        ? '. "$0" "$@"'
        : 'exec sh scripts/test-rust.sh "$@"';
      const script = [
        'shim_posix=$(CDPATH= cd "$TERMAL_TEST_SHIM_DIR" && pwd)',
        'PATH="$shim_posix:$PATH"',
        'export PATH',
        preCommand,
        invoke,
      ].filter(Boolean).join("; ");
      const shellArgs = ["-c", script, sourceViaUlimitMock ? "scripts/test-rust.sh" : "wrapper-test", ...args];
      try {
        const { stdout, stderr } = await promisify(execFile)(shell, shellArgs, {
          cwd: repoDir,
          env,
          encoding: "utf8",
          windowsHide: true,
        });
        return { status: 0, stdout, stderr };
      } catch (error) {
        const status = typeof error.code === "number" ? error.code : null;
        if (sharedTempBase && receiptPath) {
          collectOwnedRetainedRun(receiptPath, status, ownedRetainedRuns);
        }
        return {
          status,
          stdout: error.stdout ?? "",
          stderr: error.stderr ?? "",
        };
      }
    },
  };
}

function assertWrapperThreads(result, expected) {
  assert.equal(
    result.status,
    0,
    `expected exit 0, got ${result.status}\nstdout:\n${result.stdout}\nstderr:\n${result.stderr}`,
  );
  const line = result.stdout.split(/\r?\n/u).find((entry) => entry.startsWith("STUB_RUST_TEST_THREADS="));
  assert.ok(line, `missing STUB_RUST_TEST_THREADS in stdout:\n${result.stdout}`);
  assert.equal(line.slice("STUB_RUST_TEST_THREADS=".length).trim(), expected, result.stdout);
  assert.ok(
    result.stdout.includes(`test threads=${expected}`),
    `wrapper banner did not report test threads=${expected}:\n${result.stdout}`,
  );
}

describe("rust-wrapper", { concurrency: 4 }, () => {
test("scripts/test-rust.sh reports a Cargo exit only when the child ran", async (t) => {
  const fixture = createRustWrapperFixture(t);
  const exitFile = join(fixture.root, "cargo.exit");
  const extraEnv = { TERMAL_RUST_EXIT_FILE: exitFile };
  const refused = await fixture.runAsync({ extraEnv: { ...extraEnv, TERMAL_TEST_THREADS: "0" } });
  assert.equal(refused.status, 2);
  assert.equal(existsSync(exitFile), false);
  fixture.writeCargoStub("process.exitCode = process.env.TERMAL_RUST_EXIT_FILE ? 3 : 2;");
  const failed = await fixture.runAsync({ extraEnv });
  assert.equal(failed.status, 2, failed.stderr);
  assert.equal(fs.readFileSync(exitFile, "utf8"), "2");
});

test("scripts/test-rust.sh preserves override precedence and rejects invalid values", async (t) => {
  const fixture = createRustWrapperFixture(t);
  fixture.writeShim("uname", "echo Linux");
  fixture.writeShim("nproc", "echo 24");

  const both = await fixture.runAsync({
    extraEnv: { TERMAL_TEST_THREADS: "6", RUST_TEST_THREADS: "2" },
    args: ["--", "--nocapture"],
  });
  assertWrapperThreads(both, "6");
  assert.ok(both.stdout.includes('STUB_ARGS=["--","--nocapture"]'), both.stdout);

  const rustOnly = await fixture.runAsync({ extraEnv: { RUST_TEST_THREADS: "5" } });
  assertWrapperThreads(rustOnly, "5");

  for (const bad of ["0", "00", "abc", "-1", "1 6"]) {
    const failed = await fixture.runAsync({ extraEnv: { TERMAL_TEST_THREADS: bad } });
    assert.equal(failed.status, 2, `expected exit 2 for TERMAL_TEST_THREADS=${bad}, stderr:\n${failed.stderr}`);
    assert.match(failed.stderr, /TERMAL_TEST_THREADS must be a positive integer/u);
  }
});

for (const [index, [os, nprocBody, getconfBody, numProcs, expected]] of [
  ["Linux", "echo 2", "exit 1", undefined, "4"],
  ["Linux", "echo 8", "exit 1", undefined, "4"],
  ["Linux", "echo 16", "exit 1", undefined, "8"],
  ["Linux", "echo 24", "exit 1", undefined, "12"],
  ["Linux", "echo 144", "exit 1", undefined, "12"],
  ["Linux", "printf '  0016\\r\\n'", "exit 1", undefined, "8"],
  ["Linux", "printf '1 6\\n'", "exit 1", undefined, "4"],
  ["Linux", "printf '1\\n6\\n'", "exit 1", undefined, "4"],
  ["Linux", "exit 1", "echo 20", undefined, "10"],
  ["Linux", "exit 1", "exit 1", undefined, "4"],
  ["MINGW64_NT-10.0", "exit 1", "exit 1", "18", "9"],
  ["MINGW64_NT-10.0", "exit 1", "exit 1", "1 6", "4"],
  ["MINGW64_NT-10.0", "exit 1", "exit 1", "bogus", "4"],
].entries()) {
  test(`scripts/test-rust.sh scales default threads with CPU count and clamps 4..=12 (#${index + 1})`, async (t) => {
    const fixture = createRustWrapperFixture(t);
    fixture.writeShim("uname", `echo ${os}`);
    fixture.writeShim("nproc", nprocBody);
    fixture.writeShim("getconf", getconfBody);
    fixture.writeShim("sysctl", "exit 1");
    const result = await fixture.runAsync({ extraEnv: { NUMBER_OF_PROCESSORS: numProcs } });
    assertWrapperThreads(result, expected);
  });
}

for (const [index, { soft, hard, expected }] of [
  { soft: "256", hard: "256", expected: "4" },
  { soft: "512", hard: "512", expected: "4" },
  { soft: "fail", hard: "fail", expected: "4" },
  { soft: "1024", hard: "1024", expected: "12" },
  { soft: "2048", hard: "4096", expected: "12" },
  { soft: "unlimited", hard: "unlimited", expected: "12" },
  { soft: "256", hard: "4096", expected: "12" },
].entries()) {
  test(`scripts/test-rust.sh handles Darwin low, unknown, raised, high, and unlimited FD limits deterministically (#${index + 1})`, async (t) => {
    const fixture = createRustWrapperFixture(t);
    fixture.writeShim("uname", "echo Darwin");
    fixture.writeShim("sysctl", "echo 24");
    fixture.writeShim("getconf", "echo 24");
    const preCommand = soft === "fail"
      ? "ulimit() { return 1; }"
      : [
          `mock_soft=${soft}`,
          `mock_hard=${hard}`,
          'ulimit() { if [ "$1" = "-S" ] && [ "$2" = "-n" ] && [ "$#" -eq 2 ]; then echo "$mock_soft"; elif [ "$1" = "-H" ] && [ "$2" = "-n" ] && [ "$#" -eq 2 ]; then echo "$mock_hard"; elif [ "$1" = "-S" ] && [ "$2" = "-n" ] && [ "$#" -eq 3 ]; then mock_soft=$3; return 0; else return 1; fi; }',
        ].join("; ");
    const result = await fixture.runAsync({ preCommand, sourceViaUlimitMock: true });
    assertWrapperThreads(result, expected);
  });
}
});

function createGitCheckout(t, { ignoreTmp = true } = {}) {
  const base = sandbox(t);
  const main = join(base, "repo");
  mkdirSync(main);
  const env = isolatedGitEnvironment(process.env);
  for (const key of Object.keys(env)) {
    if ([
      "TERMAL_TEST_USER_TEMP",
      "TERMAL_TEST_RUN_ROOT",
      "NODE_COMPILE_CACHE",
      "TERMAL_TEST_CARGO",
      "WSL_INTEROP",
      "WSLENV",
    ].includes(key.toUpperCase())) {
      delete env[key];
    }
  }
  const git = (args, cwd = main) => execFileSync("git", args, {
    cwd, env, encoding: "utf8", windowsHide: true,
  });
  git(["init", "--quiet", "--template="]);
  for (const [key, value] of [
    ["user.name", "TermAl Test"],
    ["user.email", "test@example.invalid"],
    ["core.autocrlf", "false"],
    ["core.hooksPath", process.platform === "win32" ? "NUL" : "/dev/null"],
  ]) git(["config", key, value]);
  writeFileSync(join(main, "tracked.txt"), "ok\n");
  if (ignoreTmp) writeFileSync(join(main, ".gitignore"), ".tmp\n");
  git(["add", "--all"]);
  git(["commit", "--quiet", "--no-gpg-sign", "-m", "initial"]);
  const canonicalMain = fs.realpathSync.native(main);
  return { base, main: canonicalMain, git, env };
}

test("missing explicit TERMAL_TEST_USER_TEMP parent directories are provisioned safely without ENOENT", async (t) => {
  const base = sandbox(t);
  const missingUserTemp = join(base, "missing-parent", "tshort");
  assert.equal(existsSync(dirname(missingUserTemp)), false);
  const moduleUrl = new URL("./test-temp-root.mjs", import.meta.url).href;
  const env = { ...process.env, TERMAL_TEST_USER_TEMP: missingUserTemp };
  delete env.TERMAL_TEST_RUN_ROOT;
  const direct = spawnSync(process.execPath, ["--input-type=module", "-e", `
    import { testTempDirectory } from ${JSON.stringify(moduleUrl)};
    console.log(testTempDirectory());
  `], { env, encoding: "utf8", windowsHide: true });
  assert.equal(direct.error, undefined);
  assert.equal(direct.status, 0, direct.stderr);
  assert.equal(direct.stdout.trim(), join(missingUserTemp, "termal", "tests"));
  assert.equal(existsSync(join(missingUserTemp, "termal", "tests")), true);

  const missingForWrapper = join(base, "wrapper-missing-parent", "tshort");
  const wrapped = await child(missingForWrapper, `
    const assert = require('node:assert/strict');
    const fs = require('node:fs');
    assert.equal(process.env.TERMAL_TEST_USER_TEMP, ${JSON.stringify(missingForWrapper)});
    assert.equal(fs.existsSync(process.env.TERMAL_TEST_RUN_ROOT), true);
  `);
  assert.equal(wrapped.exitCode, 0);
  assert.equal(existsSync(wrapped.runRoot), false);

  const blocker = join(base, "file-blocker");
  writeFileSync(blocker, "not-a-directory");
  const blocked = spawnSync(process.execPath, ["--input-type=module", "-e", `
    import { testTempDirectory } from ${JSON.stringify(moduleUrl)};
    testTempDirectory();
  `], {
    env: { ...env, TERMAL_TEST_USER_TEMP: join(blocker, "child") },
    encoding: "utf8",
    windowsHide: true,
  });
  assert.notEqual(blocked.status, 0);
  assert.match(blocked.stderr, /not a directory/u);
});

test("prepareLauncherTestTemp provisions repository-local temp from main and linked worktrees and separates runs", (t) => {
  const { base, main, git, env } = createGitCheckout(t, { ignoreTmp: true });
  assert.equal(existsSync(join(main, ".tmp")), false);
  const linked = join(base, "linked-wt");
  git(["worktree", "add", "--quiet", "--detach", linked, "HEAD"]);
  const cleanEnv = { ...env };
  delete cleanEnv.TERMAL_TEST_USER_TEMP;
  delete cleanEnv.TERMAL_TEST_RUN_ROOT;
  delete cleanEnv.NODE_COMPILE_CACHE;

  const first = prepareLauncherTestTemp({ root: main, env: cleanEnv });
  const second = prepareLauncherTestTemp({ root: linked, env: cleanEnv });
  const expectedUserTemp = join(main, ".tmp", "t");
  assert.equal(first.userTemp, expectedUserTemp);
  assert.equal(second.userTemp, expectedUserTemp);
  assert.equal(first.ownedRunRoot, true);
  assert.equal(second.ownedRunRoot, true);
  assert.notEqual(first.runRoot, second.runRoot);
  assert.equal(dirname(first.runRoot), join(expectedUserTemp, "termal", "tests"));
  assert.equal(dirname(second.runRoot), join(expectedUserTemp, "termal", "tests"));
  assert.ok(basename(first.runRoot).startsWith("run-"));
  assert.ok(basename(second.runRoot).startsWith("run-"));
  assert.equal(git(["status", "--porcelain", "--untracked-files=all"], main), "");
  assert.equal(git(["status", "--porcelain", "--untracked-files=all"], linked), "");

  assert.equal(cleanupLauncherTestTemp(first, { removeRunRoot: true }).removed, true);
  assert.equal(existsSync(first.runRoot), false);
  assert.equal(existsSync(second.runRoot), true);
  assert.equal(cleanupLauncherTestTemp(second, { removeRunRoot: false }).removed, false);
  assert.equal(existsSync(second.runRoot), true);
  assert.equal(cleanupLauncherTestTemp(second, { removeRunRoot: true }).removed, true);
  assert.equal(existsSync(second.runRoot), false);

  const withoutIgnore = createGitCheckout(t, { ignoreTmp: false });
  const fallback = prepareLauncherTestTemp({ root: withoutIgnore.main, env: cleanEnv });
  assert.equal(fallback.userTemp, join(withoutIgnore.main, ".git", "t"));
  assert.equal(withoutIgnore.git(["status", "--porcelain", "--untracked-files=all"], withoutIgnore.main), "");
  assert.equal(cleanupLauncherTestTemp(fallback, { removeRunRoot: true }).removed, true);
});

test("prepareLauncherTestTemp preserves explicit overrides, rejects links, and normalizes Windows env keys", (t) => {
  const { base, main, env } = createGitCheckout(t, { ignoreTmp: true });
  const explicitTemp = join(base, "explicit-missing", "temp");
  const callerRunRoot = join(resolve(explicitTemp), "termal", "tests", "run-caller-owned");
  const prepared = prepareLauncherTestTemp({
    root: main,
    env: { ...env, TERMAL_TEST_USER_TEMP: explicitTemp, TERMAL_TEST_RUN_ROOT: callerRunRoot },
  });
  assert.equal(prepared.userTemp, resolve(explicitTemp));
  assert.equal(prepared.runRoot, callerRunRoot);
  assert.equal(prepared.ownedRunRoot, false);
  assert.equal(existsSync(callerRunRoot), true);
  assert.equal(cleanupLauncherTestTemp(prepared, { removeRunRoot: true }).removed, false);
  assert.equal(existsSync(callerRunRoot), true);

  const untouchedMissing = join(base, "never-created-user-temp");
  assert.throws(
    () => prepareLauncherTestTemp({
      root: main,
      env: { ...env, TERMAL_TEST_USER_TEMP: untouchedMissing, TERMAL_TEST_RUN_ROOT: join(untouchedMissing, "termal", "tests", "arbitrary") },
    }),
    /run-\*/u,
  );
  assert.equal(existsSync(untouchedMissing), false);

  const outside = join(base, "outside-link-target");
  mkdirSync(outside);
  symlinkSync(outside, join(main, ".tmp"), process.platform === "win32" ? "junction" : "dir");
  const unsetEnv = { ...env };
  delete unsetEnv.TERMAL_TEST_USER_TEMP;
  delete unsetEnv.TERMAL_TEST_RUN_ROOT;
  assert.throws(() => prepareLauncherTestTemp({ root: main, env: unsetEnv }), /not a plain directory/u);
  assert.deepEqual(readdirSync(outside), []);

  const winEnv = {
    Temp: "C:\\stale-temp",
    Tmp: "C:\\stale-tmp",
    tmpdir: "C:\\stale-tmpdir",
    termal_test_user_temp: "C:\\stale-user-temp",
    node_compile_cache: "C:\\stale-user-cache",
  };
  applyTestTempEnvironment(winEnv, prepared, "win32");
  assert.equal(winEnv.TEMP, prepared.runRoot);
  assert.equal(winEnv.TMP, prepared.runRoot);
  assert.equal(winEnv.TMPDIR, prepared.runRoot);
  assert.equal(winEnv.TERMAL_TEST_USER_TEMP, prepared.userTemp);
  assert.equal(winEnv.TERMAL_TEST_RUN_ROOT, prepared.runRoot);
  assert.equal(winEnv.NODE_COMPILE_CACHE, prepared.compileCache);
  assert.equal(winEnv.Temp, undefined);
  assert.equal(winEnv.Tmp, undefined);
  assert.equal(winEnv.tmpdir, undefined);
  assert.equal(winEnv.termal_test_user_temp, undefined);
  assert.equal(winEnv.node_compile_cache, undefined);
});

test("prepareLauncherTestTemp preserves run-root-only override and protects active caller roots from sweep", (t) => {
  const { base, main, env } = createGitCheckout(t, { ignoreTmp: true });
  const fakeOsTemp = join(base, "os-temp");
  mkdirSync(fakeOsTemp);
  const callerRunRoot = join(fakeOsTemp, "termal", "tests", "run-legacy-only");
  mkdirSync(callerRunRoot, { recursive: true });
  writeFileSync(join(callerRunRoot, "caller.txt"), "keep");
  const old = new Date(0);
  utimesSync(callerRunRoot, old, old);

  const runRootOnlyEnv = { ...env, TERMAL_TEST_RUN_ROOT: callerRunRoot };
  const firstActive = prepareLauncherTestTemp({
    root: main,
    env: runRootOnlyEnv,
    osTmpDir: fakeOsTemp,
  });
  const secondActive = prepareLauncherTestTemp({
    root: main,
    env: runRootOnlyEnv,
    osTmpDir: fakeOsTemp,
  });
  assert.equal(firstActive.userTemp, resolve(fakeOsTemp));
  assert.equal(firstActive.runRoot, resolve(callerRunRoot));
  assert.equal(firstActive.ownedRunRoot, false);
  assert.equal(secondActive.ownedRunRoot, false);
  assert.notEqual(firstActive.ownedLease.path, secondActive.ownedLease.path);

  // Release the first launch while the second still holds its own lease, then
  // backdate the directory mtime again so only the remaining live lease
  // protects the shared caller-owned root from the concurrent sweep.
  assert.equal(cleanupLauncherTestTemp(firstActive, { removeRunRoot: true }).removed, false);
  assert.equal(existsSync(firstActive.ownedLease.path), false);
  assert.equal(existsSync(secondActive.ownedLease.path), true);
  utimesSync(callerRunRoot, old, old);

  const concurrent = prepareLauncherTestTemp({
    root: main,
    env: { ...env, TERMAL_TEST_USER_TEMP: fakeOsTemp },
  });
  assert.equal(existsSync(join(callerRunRoot, "caller.txt")), true);
  assert.equal(cleanupLauncherTestTemp(concurrent, { removeRunRoot: true }).removed, true);

  // Releasing the last active launch removes the remaining lease, leaving only caller files.
  assert.equal(cleanupLauncherTestTemp(secondActive, { removeRunRoot: true }).removed, false);
  assert.deepEqual(readdirSync(callerRunRoot), ["caller.txt"]);

  // A default-owned run root borrowed by a second launch via explicit
  // TERMAL_TEST_RUN_ROOT must not be deleted while the borrower's lease lives.
  const ownerRun = prepareLauncherTestTemp({
    root: main,
    env: { ...env, TERMAL_TEST_USER_TEMP: fakeOsTemp },
  });
  const borrowerRun = prepareLauncherTestTemp({
    root: main,
    env: { ...env, TERMAL_TEST_USER_TEMP: fakeOsTemp, TERMAL_TEST_RUN_ROOT: ownerRun.runRoot },
  });
  assert.equal(cleanupLauncherTestTemp(ownerRun, { removeRunRoot: true }).removed, false);
  assert.equal(existsSync(ownerRun.runRoot), true);
  assert.equal(cleanupLauncherTestTemp(borrowerRun, { removeRunRoot: true }).removed, false);
  assert.equal(cleanupLauncherTestTemp(ownerRun, { removeRunRoot: true }).removed, true);
  assert.equal(existsSync(ownerRun.runRoot), false);

  // If a borrower arrives while retirement is in progress (including during
  // `rmSync`, since the unique claim lives in the disjoint `<product>/retiring`
  // directory until deletion settles), the borrower is rejected and the claim
  // is released once removal finishes (or fails).
  const retiringOwner = prepareLauncherTestTemp({
    root: main,
    env: { ...env, TERMAL_TEST_USER_TEMP: fakeOsTemp },
  });
  const retiringDir = join(fakeOsTemp, "termal", "retiring");
  let borrowerAttempted = false;
  let borrowerError;
  let claimsDuringRm = 0;
  const originalRmSync = fs.rmSync;
  const mockRm = t.mock.method(fs, "rmSync", (path, ...args) => {
    if (!borrowerAttempted && path === retiringOwner.runRoot) {
      borrowerAttempted = true;
      claimsDuringRm = readdirSync(retiringDir).length;
      try {
        prepareLauncherTestTemp({
          root: main,
          env: { ...env, TERMAL_TEST_USER_TEMP: fakeOsTemp, TERMAL_TEST_RUN_ROOT: retiringOwner.runRoot },
        });
      } catch (error) {
        borrowerError = error;
      }
    }
    return originalRmSync(path, ...args);
  });
  syncBuiltinESMExports();
  try {
    assert.equal(cleanupLauncherTestTemp(retiringOwner, { removeRunRoot: true }).removed, true);
  } finally {
    mockRm.mock.restore();
    syncBuiltinESMExports();
  }
  assert.equal(borrowerAttempted, true);
  assert.equal(claimsDuringRm, 1);
  assert.match(borrowerError?.message ?? "", /being retired/u);
  assert.equal(existsSync(retiringOwner.runRoot), false);
  assert.deepEqual(readdirSync(retiringDir), []);

  // Disjoint namespace: `run-demo.retiring` as a valid explicit run-* directory
  // never interferes with `run-demo`, dead retirement claims (and stale staging
  // files) never block explicit retries, and claims are matched by filesystem
  // `(dev, ino)` so case-insensitive aliases like `run-DEMO` are still blocked.
  const demoRun = join(fakeOsTemp, "termal", "tests", "run-demo");
  const demoRetiringDir = join(fakeOsTemp, "termal", "tests", "run-demo.retiring");
  mkdirSync(demoRun, { recursive: true });
  mkdirSync(demoRetiringDir, { recursive: true });
  const demoMeta = fs.lstatSync(demoRun, { bigint: true });
  const deadClaimFile = join(retiringDir, "retiring-2147483647-dead.json");
  writeFileSync(deadClaimFile, JSON.stringify({
    version: 1,
    pid: 2147483647,
    runName: "run-demo",
    dev: demoMeta.dev.toString(),
    ino: demoMeta.ino.toString(),
  }));
  const staleStaging = join(retiringDir, ".tmp-2147483647-abandoned");
  writeFileSync(staleStaging, "{");
  utimesSync(staleStaging, old, old);
  const retriedBorrower = prepareLauncherTestTemp({
    root: main,
    env: { ...env, TERMAL_TEST_USER_TEMP: fakeOsTemp, TERMAL_TEST_RUN_ROOT: demoRun },
  });
  assert.equal(cleanupLauncherTestTemp(retriedBorrower, { removeRunRoot: true }).removed, false);
  utimesSync(deadClaimFile, old, old);
  const sweptRun = prepareLauncherTestTemp({
    root: main,
    env: { ...env, TERMAL_TEST_USER_TEMP: fakeOsTemp },
  });
  assert.equal(existsSync(deadClaimFile), false);
  assert.equal(existsSync(staleStaging), false);
  assert.equal(cleanupLauncherTestTemp(sweptRun, { removeRunRoot: true }).removed, true);

  // Concurrent claim disappearance between lstat and readFileSync (ENOENT)
  // during the borrower's post-lease claim check (after sweepDeadRetiringClaims
  // and pre-creation check finish) must not reject an unrelated explicit borrower.
  const vanishingClaim = join(retiringDir, "retiring-999999-vanishing.json");
  writeFileSync(vanishingClaim, JSON.stringify({
    version: 1,
    pid: process.pid,
    runName: "run-other",
    dev: "0",
    ino: "0",
  }));
  let vanishReads = 0;
  const originalReadFile = fs.readFileSync;
  const mockVanish = t.mock.method(fs, "readFileSync", (path, ...args) => {
    if (path === vanishingClaim) {
      vanishReads += 1;
      if (vanishReads === 3) {
        rmSync(vanishingClaim, { force: true });
        throw Object.assign(new Error("ENOENT"), { code: "ENOENT" });
      }
    }
    return originalReadFile(path, ...args);
  });
  syncBuiltinESMExports();
  try {
    const unrelated = prepareLauncherTestTemp({
      root: main,
      env: { ...env, TERMAL_TEST_USER_TEMP: fakeOsTemp, TERMAL_TEST_RUN_ROOT: demoRun },
    });
    assert.equal(cleanupLauncherTestTemp(unrelated, { removeRunRoot: true }).removed, false);
  } finally {
    mockVanish.mock.restore();
    syncBuiltinESMExports();
  }
  assert.equal(vanishReads, 3);

  // Two concurrent sweepers + explicit borrower recreation interleaving:
  // sweeper 2 holds its retirement claim while paused before rmSync; sweeper 1
  // removes the stale directory and releases its claim; a borrower arriving
  // for that same run name must be refused (keeping the name reserved until
  // all sweepers settle), even if a brand-new directory with a different inode
  // appeared at that path.
  const twoSweeperRun = join(fakeOsTemp, "termal", "tests", "run-two-sweepers");
  const twoSweeperAlias = join(fakeOsTemp, "termal", "tests", "run-TWO-SWEEPERS");
  mkdirSync(twoSweeperRun, { recursive: true });
  utimesSync(twoSweeperRun, old, old);
  let pausedSweeperEntered = false;
  let borrowerBlockedWhileAbsent = false;
  let borrowerBlockedAfterRecreate = false;
  let linuxAliasBlockedWhileAbsent = false;
  let linuxAliasBlockedAfterRecreate = false;
  const originalRmSyncForTwoSweepers = fs.rmSync;
  let interceptActive = true;
  const mockTwoSweepers = t.mock.method(fs, "rmSync", (targetPath, options) => {
    if (interceptActive && targetPath === twoSweeperRun) {
      interceptActive = false;
      pausedSweeperEntered = true;
      // Sweeper 1 completes removal and releases its own claim while sweeper 2
      // is paused before calling rmSync.
      const sweeper1Removed = sweepStaleTestRuns(join(fakeOsTemp, "termal", "tests"));
      assert.equal(sweeper1Removed.includes(twoSweeperRun), true);
      assert.equal(existsSync(twoSweeperRun), false);
      // Borrower cannot recreate run-two-sweepers while sweeper 2's claim is live.
      assert.throws(
        () => prepareLauncherTestTemp({
          root: main,
          env: { ...env, TERMAL_TEST_USER_TEMP: fakeOsTemp, TERMAL_TEST_RUN_ROOT: twoSweeperRun },
        }),
        /being retired/u,
      );
      assert.equal(existsSync(twoSweeperRun), false);
      borrowerBlockedWhileAbsent = true;
      // Equivalent case spellings remain reserved even under Linux (e.g. a
      // case-insensitive WSL /mnt/<drive> or SMB/NTFS mount).
      assert.throws(
        () => prepareLauncherTestTemp({
          root: main,
          platform: "linux",
          env: { ...env, TERMAL_TEST_USER_TEMP: fakeOsTemp, TERMAL_TEST_RUN_ROOT: twoSweeperAlias },
        }),
        /being retired/u,
      );
      assert.equal(existsSync(twoSweeperAlias), false);
      linuxAliasBlockedWhileAbsent = true;
      // Even if a replacement directory with a new inode exists at that path,
      // sweeper 2's live claim still reserves the runName (and case aliases)
      // against borrowers on every platform.
      mkdirSync(twoSweeperRun);
      assert.throws(
        () => prepareLauncherTestTemp({
          root: main,
          env: { ...env, TERMAL_TEST_USER_TEMP: fakeOsTemp, TERMAL_TEST_RUN_ROOT: twoSweeperRun },
        }),
        /being retired/u,
      );
      borrowerBlockedAfterRecreate = true;
      assert.throws(
        () => prepareLauncherTestTemp({
          root: main,
          platform: "linux",
          env: { ...env, TERMAL_TEST_USER_TEMP: fakeOsTemp, TERMAL_TEST_RUN_ROOT: twoSweeperAlias },
        }),
        /being retired/u,
      );
      linuxAliasBlockedAfterRecreate = true;
    }
    return originalRmSyncForTwoSweepers(targetPath, options);
  });
  syncBuiltinESMExports();
  try {
    sweepStaleTestRuns(join(fakeOsTemp, "termal", "tests"));
  } finally {
    mockTwoSweepers.mock.restore();
    syncBuiltinESMExports();
  }
  assert.equal(pausedSweeperEntered, true);
  assert.equal(borrowerBlockedWhileAbsent, true);
  assert.equal(borrowerBlockedAfterRecreate, true);
  assert.equal(linuxAliasBlockedWhileAbsent, true);
  assert.equal(linuxAliasBlockedAfterRecreate, true);
  assert.equal(existsSync(twoSweeperRun), false);
  assert.deepEqual(readdirSync(retiringDir), []);
  // Once all sweepers settle, a borrower can safely create and use the run root.
  const postSweeperBorrower = prepareLauncherTestTemp({
    root: main,
    env: { ...env, TERMAL_TEST_USER_TEMP: fakeOsTemp, TERMAL_TEST_RUN_ROOT: twoSweeperRun },
  });
  assert.equal(cleanupLauncherTestTemp(postSweeperBorrower, { removeRunRoot: true }).removed, false);

  // An abandoned lease staging file left by an interrupted borrower must not
  // block retirement of the run root.
  const abandonedStageOwner = prepareLauncherTestTemp({
    root: main,
    env: { ...env, TERMAL_TEST_USER_TEMP: fakeOsTemp },
  });
  writeFileSync(join(abandonedStageOwner.runRoot, ".termal-test-run.staging-2147483647-partial"), "{");
  assert.equal(cleanupLauncherTestTemp(abandonedStageOwner, { removeRunRoot: true }).removed, true);
  assert.equal(existsSync(abandonedStageOwner.runRoot), false);

  // On case-insensitive volumes (Windows/macOS), an active retirement claim
  // bound to `(runName, dev, ino)` blocks a borrower using a different-case alias.
  if (process.platform === "win32" || process.platform === "darwin") {
    const aliasPath = join(fakeOsTemp, "termal", "tests", "run-DEMO");
    let aliasMeta;
    try {
      aliasMeta = fs.lstatSync(aliasPath, { bigint: true });
    } catch (error) {
      if (error.code !== "ENOENT") throw error;
    }
    if (aliasMeta && aliasMeta.dev === demoMeta.dev && aliasMeta.ino === demoMeta.ino) {
      const liveAliasClaim = join(retiringDir, `retiring-${process.pid}-alias.json`);
      writeFileSync(liveAliasClaim, JSON.stringify({
        version: 1,
        pid: process.pid,
        runName: "run-demo",
        dev: demoMeta.dev.toString(),
        ino: demoMeta.ino.toString(),
      }));
      try {
        assert.throws(
          () => prepareLauncherTestTemp({
            root: main,
            env: { ...env, TERMAL_TEST_USER_TEMP: fakeOsTemp, TERMAL_TEST_RUN_ROOT: aliasPath },
          }),
          /being retired/u,
        );
      } finally {
        rmSync(liveAliasClaim, { force: true });
      }
    }
  }

  const failingOwner = prepareLauncherTestTemp({
    root: main,
    env: { ...env, TERMAL_TEST_USER_TEMP: fakeOsTemp },
  });
  const failMock = t.mock.method(fs, "rmSync", () => {
    throw Object.assign(new Error("injected busy"), { code: "EBUSY", errno: -16 });
  });
  syncBuiltinESMExports();
  try {
    const failedCleanup = cleanupLauncherTestTemp(failingOwner, { removeRunRoot: true });
    assert.equal(failedCleanup.removed, false);
    assert.match(failedCleanup.error?.message ?? "", /EBUSY/u);
  } finally {
    failMock.mock.restore();
    syncBuiltinESMExports();
  }
  assert.deepEqual(readdirSync(retiringDir), []);
  assert.equal(cleanupLauncherTestTemp(failingOwner, { removeRunRoot: true }).removed, true);
});

test("cleanupLauncherTestTemp refuses recursive deletion when an ancestor is replaced with a link", (t) => {
  const { base, main, env } = createGitCheckout(t, { ignoreTmp: true });
  const unsetEnv = { ...env };
  delete unsetEnv.TERMAL_TEST_USER_TEMP;
  delete unsetEnv.TERMAL_TEST_RUN_ROOT;
  const prepared = prepareLauncherTestTemp({ root: main, env: unsetEnv });
  const runName = basename(prepared.runRoot);
  const testsDir = prepared.productTestsRoot;
  const movedTests = join(base, "moved-tests");
  const outsideTarget = join(base, "outside-victim");
  mkdirSync(join(outsideTarget, runName), { recursive: true });
  writeFileSync(join(outsideTarget, runName, "precious.txt"), "must-survive");

  fs.renameSync(testsDir, movedTests);
  symlinkSync(outsideTarget, testsDir, process.platform === "win32" ? "junction" : "dir");
  const cleanup = cleanupLauncherTestTemp(prepared, { removeRunRoot: true });
  assert.equal(cleanup.removed, false);
  assert.ok(cleanup.error, "expected ancestor-replacement error");
  assert.match(cleanup.error.message, /not a plain directory/u);
  assert.equal(existsSync(join(outsideTarget, runName, "precious.txt")), true);

  // Restore real directory so test teardown removes everything cleanly.
  rmSync(testsDir, { recursive: false });
  fs.renameSync(movedTests, testsDir);
  assert.equal(cleanupLauncherTestTemp(prepared, { removeRunRoot: true }).removed, true);
});

test("prepareLauncherTestTemp enforces the Windows 67-byte Rust fixture budget when requested", (t) => {
  const { base, main, env } = createGitCheckout(t, { ignoreTmp: true });
  const longUserTemp = join(base, "a".repeat(WINDOWS_FIXTURE_DIRECTORY_BUDGET));
  const assertUserTempRefusal = (error) => {
    assert.match(error.message, /Windows Rust fixture directory budget exceeded \(/u);
    assert.match(error.message, /TERMAL_TEST_USER_TEMP/u);
    assert.doesNotMatch(error.message, /for repository-local fixtures/u);
    return true;
  };
  assert.throws(
    () => prepareLauncherTestTemp({
      root: main,
      repositoryRoots: [],
      env: { ...env, TERMAL_TEST_USER_TEMP: longUserTemp },
      platform: "win32",
      enforceWindowsFixtureBudget: true,
    }),
    assertUserTempRefusal,
  );
  // Refusal happens before creating a launcher-owned or explicit run-* directory.
  const testsDir = join(longUserTemp, "termal", "tests");
  assert.deepEqual(existsSync(testsDir) ? readdirSync(testsDir) : [], []);
  const explicitLongRun = join(testsDir, "run-explicit-over-budget");
  assert.throws(
    () => prepareLauncherTestTemp({
      root: main,
      repositoryRoots: [],
      env: { ...env, TERMAL_TEST_USER_TEMP: longUserTemp, TERMAL_TEST_RUN_ROOT: explicitLongRun },
      platform: "win32",
      enforceWindowsFixtureBudget: true,
    }),
    assertUserTempRefusal,
  );
  assert.equal(existsSync(explicitLongRun), false);

  // For direct focused cargo test on Windows, a short explicit run-x child that
  // fits exactly within the 67-byte canonical UTF-8 budget is accepted even
  // when a wrapper's generated run-XXXXXX sibling would exceed 67 bytes.
  if (process.platform === "win32") {
    const requiredRoomBytes = Math.max(
      Buffer.byteLength("\\bXXXXXX\\p\\termal\\tests\\run-x", "utf8"),
      Buffer.byteLength("\\bXXXXXX\\r\\.tmp", "utf8"),
    );
    const parentDir = shortWindowsFixtureParent(requiredRoomBytes, { repoDir: dirname(repoScriptsDir) });
    const shortDir = parentDir ? mkdtempSync(join(parentDir, "b")) : undefined;
    if (shortDir) t.after(() => rmSync(shortDir, { recursive: true, force: true }));
    const canonicalShortDir = shortDir
      ? fs.realpathSync.native(shortDir).replace(/^\\\\\?\\UNC\\/, "\\\\").replace(/^\\\\\?\\/, "")
      : "";
    const targetUserTempBytes = WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("\\termal\\tests\\run-x", "utf8");
    const padBytes = shortDir ? targetUserTempBytes - Buffer.byteLength(canonicalShortDir, "utf8") - 1 : 0;
    const shortRoot = shortDir ? join(canonicalShortDir, "r") : undefined;
    if (shortRoot) mkdirSync(shortRoot, { recursive: true });
    if (shortRoot && padBytes > 0 && Buffer.byteLength(join(shortRoot, ".tmp"), "utf8") <= WINDOWS_FIXTURE_DIRECTORY_BUDGET) {
      // Explicitly verify the user-temp refusal path (not masked by checkout .tmp)
      // for both launcher-owned and explicit run-* roots.
      assert.throws(
        () => prepareLauncherTestTemp({
          root: shortRoot,
          env: { ...env, TERMAL_TEST_USER_TEMP: longUserTemp },
          platform: "win32",
          enforceWindowsFixtureBudget: true,
        }),
        assertUserTempRefusal,
      );
      assert.throws(
        () => prepareLauncherTestTemp({
          root: shortRoot,
          env: { ...env, TERMAL_TEST_USER_TEMP: longUserTemp, TERMAL_TEST_RUN_ROOT: explicitLongRun },
          platform: "win32",
          enforceWindowsFixtureBudget: true,
        }),
        assertUserTempRefusal,
      );
      assert.equal(existsSync(explicitLongRun), false);
      const exactUserTemp = join(canonicalShortDir, "p".repeat(padBytes));
      const exactRunRoot = join(exactUserTemp, "termal", "tests", "run-x");
      const directFit = prepareLauncherTestTemp({
        root: shortRoot,
        env: { ...env, TERMAL_TEST_USER_TEMP: exactUserTemp, TERMAL_TEST_RUN_ROOT: exactRunRoot },
        platform: "win32",
        enforceWindowsFixtureBudget: "direct",
      });
      assert.equal(directFit.runRoot, resolve(exactRunRoot));
      assert.equal(
        Buffer.byteLength(fs.realpathSync.native(directFit.runRoot).replace(/^\\\\\?\\UNC\\/, "\\\\").replace(/^\\\\\?\\/, ""), "utf8"),
        WINDOWS_FIXTURE_DIRECTORY_BUDGET,
      );
      assert.equal(cleanupLauncherTestTemp(directFit, { removeRunRoot: true }).removed, false);
      assert.throws(
        () => prepareLauncherTestTemp({
          root: shortRoot,
          env: { ...env, TERMAL_TEST_USER_TEMP: exactUserTemp, TERMAL_TEST_RUN_ROOT: exactRunRoot },
          platform: "win32",
          enforceWindowsFixtureBudget: "wrapper",
        }),
        (error) => {
          assert.match(error.message, /Windows Rust fixture directory budget exceeded \(/u);
          assert.match(error.message, /TERMAL_TEST_USER_TEMP/u);
          assert.doesNotMatch(error.message, /for repository-local fixtures/u);
          return true;
        },
      );
    } else {
      t.diagnostic(`skipped exact 67-byte Windows budget check: checkout path too deep (${canonicalShortDir})`);
    }
    const repoPadBytes = shortDir
      ? WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("\\.tmp", "utf8") - Buffer.byteLength(canonicalShortDir, "utf8") - 1
      : 0;
    const candidateShortTemps = [process.env.TERMAL_TEST_USER_TEMP, shortDir ? join(canonicalShortDir, "t") : undefined].filter(Boolean);
    const shortTemp = candidateShortTemps.find((dir) => {
      try {
        const base = existsSync(dir)
          ? fs.realpathSync.native(dir).replace(/^\\\\\?\\UNC\\/, "\\\\").replace(/^\\\\\?\\/, "")
          : dir;
        return Buffer.byteLength(join(base, "termal", "tests", "run-XXXXXX"), "utf8") <= WINDOWS_FIXTURE_DIRECTORY_BUDGET;
      } catch {
        return false;
      }
    });
    if (shortDir && repoPadBytes > 0 && shortTemp) {
      const exactCheckout = join(canonicalShortDir, "c".repeat(repoPadBytes));
      const overCheckout = join(canonicalShortDir, "c".repeat(repoPadBytes + 1));
      mkdirSync(exactCheckout, { recursive: true });
      mkdirSync(overCheckout, { recursive: true });
      assert.equal(
        Buffer.byteLength(join(fs.realpathSync.native(exactCheckout).replace(/^\\\\\?\\UNC\\/, "\\\\").replace(/^\\\\\?\\/, ""), ".tmp"), "utf8"),
        WINDOWS_FIXTURE_DIRECTORY_BUDGET,
      );
      assert.equal(
        Buffer.byteLength(join(fs.realpathSync.native(overCheckout).replace(/^\\\\\?\\UNC\\/, "\\\\").replace(/^\\\\\?\\/, ""), ".tmp"), "utf8"),
        WINDOWS_FIXTURE_DIRECTORY_BUDGET + 1,
      );
      const fitRepo = prepareLauncherTestTemp({
        root: exactCheckout,
        env: { ...env, TERMAL_TEST_USER_TEMP: shortTemp },
        platform: "win32",
        enforceWindowsFixtureBudget: "wrapper",
      });
      assert.equal(cleanupLauncherTestTemp(fitRepo, { removeRunRoot: true }).removed, true);
      assert.throws(
        () => prepareLauncherTestTemp({
          root: overCheckout,
          env: { ...env, TERMAL_TEST_USER_TEMP: shortTemp },
          platform: "win32",
          enforceWindowsFixtureBudget: "wrapper",
        }),
        /Windows Rust fixture directory budget exceeded for repository-local fixtures/u,
      );
      assert.equal(existsSync(join(overCheckout, ".tmp")), false);
    } else {
      t.diagnostic(`skipped exact 67-byte Windows repository checkout check: checkout path too deep (${canonicalShortDir})`);
    }
  }
});

test("scripts/test-rust.sh forwards translated TERMAL_TEST_USER_TEMP across WSL Windows interop", (t) => {
  const fixture = createRustWrapperFixture(t);
  fixture.writeShim("uname", "echo Linux");
  fixture.writeShim("nproc", "echo 8");
  fixture.writeShim("cargo.exe", "echo stub-cargo");
  fixture.writeShim("cargo.Exe", "echo stub-cargo");
  fixture.writeShim("node", 'printf "LINUX_NODE_SELECTED\\n" >&2; exit 9');
  fixture.writeShim("wslpath", 'printf "C:\\\\win-path\\\\%s\\n" "$(basename "$2")"');
  fixture.writeShim(
    "node.exe",
    'printf "INTEROP_NODE=node.exe\\nINTEROP_USER_TEMP=%s\\nINTEROP_WSLENV=%s\\n" "${TERMAL_TEST_USER_TEMP:-}" "${WSLENV:-}"',
  );

  for (const [initialWslenv, expectedWslenv, cargoOverride] of [
    ["", "RUST_TEST_THREADS:TERMAL_TEST_USER_TEMP", "cargo.exe"],
    ["TERMAL_TEST_USER_TEMP/l", "RUST_TEST_THREADS:TERMAL_TEST_USER_TEMP", "cargo.exe"],
    ["TERMAL_TEST_USER_TEMP/u", "RUST_TEST_THREADS:TERMAL_TEST_USER_TEMP", "cargo.exe"],
    ["FOO/p:TERMAL_TEST_USER_TEMP/pu:BAR", "FOO/p:BAR:RUST_TEST_THREADS:TERMAL_TEST_USER_TEMP", "cargo.Exe"],
    ["TERMAL_TEST_USER_TEMP/p", "RUST_TEST_THREADS:TERMAL_TEST_USER_TEMP", "cargo.exe"],
  ]) {
    const result = fixture.run({
      extraEnv: {
        WSL_INTEROP: "1",
        WSLENV: initialWslenv,
        TERMAL_TEST_CARGO: cargoOverride,
        TERMAL_TEST_USER_TEMP: "/mnt/c/repo/.tmp/t",
      },
    });
    assert.equal(result.status, 0, `WSLENV=${initialWslenv}, cargo=${cargoOverride}\nstderr:\n${result.stderr}\nstdout:\n${result.stdout}`);
    assert.match(result.stdout, /INTEROP_NODE=node\.exe/u);
    assert.match(result.stdout, /INTEROP_USER_TEMP=C:\\win-path\\t/u);
    assert.ok(
      result.stdout.includes(`INTEROP_WSLENV=${expectedWslenv}`),
      `expected INTEROP_WSLENV=${expectedWslenv} for input ${initialWslenv}, got:\n${result.stdout}`,
    );
  }
});

test("prepareLauncherTestTemp enforces Windows 67-byte Rust fixture budget for WSL Windows Cargo interop", (t) => {
  const { base, main, env } = createGitCheckout(t, { ignoreTmp: true });
  const shimDir = join(base, "wsl-shims");
  mkdirSync(shimDir, { recursive: true });
  const writeExecutableShim = (name, body) => {
    const shimPath = join(shimDir, name);
    writeFileSync(shimPath, `#!/bin/sh\n${body}\n`);
    if (process.platform !== "win32") chmodSync(shimPath, 0o755);
    return shimPath;
  };
  writeExecutableShim("cargo.exe", "echo stub-cargo-exe");
  writeExecutableShim("cargo", "echo stub-cargo-linux");
  const inheritedPath = env.PATH ?? env.Path ?? "";
  const wslBaseEnv = { ...env };
  for (const key of Object.keys(wslBaseEnv)) {
    if (key.toUpperCase() === "PATH") delete wslBaseEnv[key];
  }
  const wslEnvWithCargoExe = { ...wslBaseEnv, WSL_INTEROP: "1", PATH: shimDir };

  // Detection matches scripts/test-rust.sh: mounted /mnt/<drive> with cargo.exe
  // or explicit TERMAL_TEST_CARGO=*.exe enables interop; Linux checkouts and
  // non-.exe cargo stay native Linux.
  assert.equal(wslWrapperUsesWindowsInterop("/mnt/c/very/long/checkout", wslEnvWithCargoExe), true);
  assert.equal(wslWrapperUsesWindowsInterop("/mnt/c/a/../b", wslEnvWithCargoExe), true);
  assert.equal(wslWrapperUsesWindowsInterop("/mnt/c/a/../..", wslEnvWithCargoExe), false);
  assert.equal(wslWrapperUsesWindowsInterop("/mnt/c/very/long/checkout", { ...wslBaseEnv, WSL_INTEROP: "1", PATH: base }), false);
  assert.equal(wslWrapperUsesWindowsInterop("/mnt/c/very/long/checkout", { ...wslBaseEnv, PATH: shimDir }), false);
  assert.equal(wslWrapperUsesWindowsInterop("/home/user/checkout", wslEnvWithCargoExe), false);
  assert.equal(
    wslWrapperUsesWindowsInterop("/home/user/checkout", { ...wslEnvWithCargoExe, TERMAL_TEST_CARGO: "cargo.exe" }),
    true,
  );
  assert.equal(
    wslWrapperUsesWindowsInterop("/mnt/c/very/long/checkout", { ...wslEnvWithCargoExe, TERMAL_TEST_CARGO: "cargo" }),
    false,
  );
  // Relative PATH entries (e.g. `./tools`) resolve against the wrapper checkout
  // after `test-rust.sh`'s `cd`, not against the launcher process cwd.
  const relToolsCheckout = join(base, "rel-tools-checkout");
  const relToolsDir = join(relToolsCheckout, "tools");
  mkdirSync(relToolsDir, { recursive: true });
  const relCargoExe = join(relToolsDir, "cargo.exe");
  writeFileSync(relCargoExe, "#!/bin/sh\nexit 0\n");
  chmodSync(relCargoExe, 0o755);
  assert.equal(
    wslWrapperUsesWindowsInterop(relToolsCheckout, {
      ...wslBaseEnv,
      WSL_INTEROP: "1",
      TERMAL_TEST_CARGO: "cargo.exe",
      PATH: "./tools",
    }),
    true,
    "explicit override must find cargo.exe through a relative PATH entry in the wrapper checkout",
  );
  // An explicitly empty PATH searches the wrapper checkout cwd (unlike unset PATH).
  const emptyPathCheckout = join(base, "empty-path-checkout");
  mkdirSync(emptyPathCheckout, { recursive: true });
  const localCargoExe = join(emptyPathCheckout, "cargo.exe");
  writeFileSync(localCargoExe, "#!/bin/sh\nexit 0\n");
  chmodSync(localCargoExe, 0o755);
  assert.equal(
    wslWrapperUsesWindowsInterop(emptyPathCheckout, {
      ...wslBaseEnv,
      WSL_INTEROP: "1",
      TERMAL_TEST_CARGO: "cargo.exe",
      PATH: "",
    }),
    true,
    "explicitly empty PATH must search the wrapper checkout cwd for cargo.exe",
  );
  assert.equal(
    wslWrapperUsesWindowsInterop(emptyPathCheckout, {
      ...wslBaseEnv,
      WSL_INTEROP: "1",
      TERMAL_TEST_CARGO: "cargo.exe",
    }),
    false,
    "unset PATH must not search the wrapper checkout cwd",
  );
  // Pre-resolved Cargo from full/live (`needsCargo`) gates takes precedence over
  // `/mnt/<drive>` + `cargo.exe` auto-detection so native Linux `cargo` is never
  // falsely refused under Windows's 67-byte budget.
  assert.equal(
    wslWrapperUsesWindowsInterop("/mnt/c/very/long/checkout", wslEnvWithCargoExe, process.platform, {
      resolvedCargo: "/usr/bin/cargo",
    }),
    false,
  );
  assert.equal(
    wslWrapperUsesWindowsInterop("/mnt/c/very/long/checkout", wslEnvWithCargoExe, process.platform, {
      resolvedCargo: "",
    }),
    false,
  );
  assert.equal(
    wslWrapperUsesWindowsInterop("/home/user/checkout", wslEnvWithCargoExe, process.platform, {
      resolvedCargo: "/mnt/c/Users/dev/.cargo/bin/cargo.exe",
    }),
    true,
  );

  // Under WSL with Windows Cargo interop, an over-budget translated Windows path
  // is rejected before creating any run-* directory.
  const longUserTemp = join(base, "wsl-long");
  const overBudgetWinTests = `C:\\${"a".repeat(48)}\\termal\\tests`;
  const shortWinTests = "C:\\t\\termal\\tests";
  const exactDirectWinTests = `C:\\${"p".repeat(WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("C:\\\\termal\\tests\\run-x", "utf8"))}\\termal\\tests`;
  assert.equal(Buffer.byteLength(`${exactDirectWinTests}\\run-x`, "utf8"), WINDOWS_FIXTURE_DIRECTORY_BUDGET);

  const canonicalMain = fs.realpathSync.native(main);
  const wslPathScript = writeExecutableShim(
    "wslpath",
    [
      'if [ "$1" != "-w" ]; then exit 2; fi',
      'if [ "$2" = "$TERMAL_TEST_CANONICAL_MAIN" ]; then printf "C:\\\\r\\n"; exit 0; fi',
      'if [ "$2" = "$TERMAL_TEST_CANONICAL_MAIN/.tmp" ]; then printf "C:\\\\r\\\\.tmp\\n"; exit 0; fi',
      'printf "%s\\n" "$TERMAL_TEST_FAKE_WIN_PATH"',
    ].join("\n"),
  );
  assert.equal(existsSync(wslPathScript), true);

  const makeInteropOptions = (fakeWinPath, extra = {}) => {
    const interopEnv = {
      ...wslBaseEnv,
      WSL_INTEROP: "1",
      TERMAL_TEST_CARGO: "cargo.exe",
      TERMAL_TEST_USER_TEMP: longUserTemp,
      TERMAL_TEST_CANONICAL_MAIN: canonicalMain,
      TERMAL_TEST_FAKE_WIN_PATH: fakeWinPath,
      PATH: `${shimDir}${delimiter}${inheritedPath}`,
      ...extra.env,
    };
    const options = {
      root: main,
      env: interopEnv,
      platform: "linux",
      enforceWindowsFixtureBudget: extra.budget ?? "wrapper",
      ...(extra.resolvedCargo !== undefined ? { resolvedCargo: extra.resolvedCargo } : {}),
    };
    if (process.platform === "win32") {
      options.translateWslPath = (posixPath) => {
        if (posixPath === canonicalMain) return "C:\\r";
        if (posixPath === join(canonicalMain, ".tmp")) return "C:\\r\\.tmp";
        return fakeWinPath;
      };
    }
    return options;
  };

  assert.throws(
    () => prepareLauncherTestTemp(makeInteropOptions(overBudgetWinTests)),
    (error) => {
      assert.match(error.message, /Windows Rust fixture directory budget exceeded \(/u);
      assert.match(error.message, /TERMAL_TEST_USER_TEMP/u);
      assert.doesNotMatch(error.message, /for repository-local fixtures/u);
      return true;
    },
  );
  const longTestsDir = join(longUserTemp, "termal", "tests");
  assert.deepEqual(existsSync(longTestsDir) ? readdirSync(longTestsDir) : [], []);

  // Under-budget translated Windows path succeeds.
  const shortPrepared = prepareLauncherTestTemp(makeInteropOptions(shortWinTests));
  assert.equal(cleanupLauncherTestTemp(shortPrepared, { removeRunRoot: true }).removed, true);

  // Direct cargo.exe test (`direct-win32`) checks the explicit run-x path,
  // populates Windows interop paths, and forwards all temp variables through
  // WSLENV while preserving POSIX paths for ordinary Linux childEnv.
  const explicitRunX = join(longTestsDir, "run-x");
  const directFit = prepareLauncherTestTemp(makeInteropOptions(exactDirectWinTests, {
    budget: "direct-win32",
    env: { TERMAL_TEST_RUN_ROOT: explicitRunX },
  }));
  assert.deepEqual(directFit.windowsInteropPaths, {
    userTemp: exactDirectWinTests.replace(/\\termal\\tests$/u, ""),
    runRoot: `${exactDirectWinTests}\\run-x`,
    compileCache: `${exactDirectWinTests.replace(/\\tests$/u, "")}\\node-compile-cache`,
  });
  const posixChildEnv = { WSLENV: "FOO/p:TEMP/u:BAR" };
  applyTestTempEnvironment(posixChildEnv, directFit, "linux");
  assert.equal(posixChildEnv.TERMAL_TEST_RUN_ROOT, directFit.runRoot);
  assert.equal(posixChildEnv.WSLENV, "FOO/p:TEMP/u:BAR");
  const winStageEnv = { WSLENV: "FOO/p:TERMAL_TEST_USER_TEMP/l:TEMP/pu:BAR" };
  applyTestTempEnvironment(winStageEnv, directFit, "linux", { wslWindowsInterop: true });
  assert.equal(winStageEnv.TERMAL_TEST_USER_TEMP, directFit.windowsInteropPaths.userTemp);
  assert.equal(winStageEnv.TERMAL_TEST_RUN_ROOT, directFit.windowsInteropPaths.runRoot);
  assert.equal(winStageEnv.TEMP, directFit.windowsInteropPaths.runRoot);
  assert.equal(winStageEnv.TMP, directFit.windowsInteropPaths.runRoot);
  assert.equal(winStageEnv.TMPDIR, directFit.windowsInteropPaths.runRoot);
  assert.equal(winStageEnv.NODE_COMPILE_CACHE, directFit.windowsInteropPaths.compileCache);
  assert.equal(
    winStageEnv.WSLENV,
    "FOO/p:BAR:TERMAL_TEST_USER_TEMP:TERMAL_TEST_RUN_ROOT:TEMP:TMP:TMPDIR:NODE_COMPILE_CACHE",
  );
  assert.equal(cleanupLauncherTestTemp(directFit, { removeRunRoot: true }).removed, false);
  assert.throws(
    () => prepareLauncherTestTemp(makeInteropOptions(exactDirectWinTests, {
      budget: "wrapper",
      env: { TERMAL_TEST_RUN_ROOT: explicitRunX },
    })),
    (error) => {
      assert.match(error.message, /Windows Rust fixture directory budget exceeded \(/u);
      assert.match(error.message, /TERMAL_TEST_USER_TEMP/u);
      assert.doesNotMatch(error.message, /for repository-local fixtures/u);
      return true;
    },
  );

  // Native Linux cargo (explicit, resolved by full/live, or direct Linux cargo)
  // skips the Windows budget.
  const nativeLinuxWrapper = prepareLauncherTestTemp(makeInteropOptions(overBudgetWinTests, {
    env: { TERMAL_TEST_CARGO: "cargo" },
  }));
  assert.equal(cleanupLauncherTestTemp(nativeLinuxWrapper, { removeRunRoot: true }).removed, true);
  const resolvedLinuxCargo = prepareLauncherTestTemp(makeInteropOptions(overBudgetWinTests, {
    resolvedCargo: "/usr/bin/cargo",
  }));
  assert.equal(cleanupLauncherTestTemp(resolvedLinuxCargo, { removeRunRoot: true }).removed, true);
  const nativeLinuxDirect = prepareLauncherTestTemp(makeInteropOptions(overBudgetWinTests, {
    budget: "direct",
  }));
  assert.equal(cleanupLauncherTestTemp(nativeLinuxDirect, { removeRunRoot: true }).removed, true);
});

test("prepareLauncherTestTemp enforces the Windows 67-byte repository-local checkout .tmp budget even with short user temp", (t) => {
  const { base, main, env } = createGitCheckout(t, { ignoreTmp: true });
  const shimDir = join(base, "wsl-repo-shims");
  mkdirSync(shimDir, { recursive: true });
  const writeExecutableShim = (name, body) => {
    const shimPath = join(shimDir, name);
    writeFileSync(shimPath, `#!/bin/sh\n${body}\n`);
    if (process.platform !== "win32") chmodSync(shimPath, 0o755);
    return shimPath;
  };
  writeExecutableShim("cargo.exe", "echo stub-cargo-exe");
  const inheritedPath = env.PATH ?? env.Path ?? "";
  const wslBaseEnv = { ...env };
  for (const key of Object.keys(wslBaseEnv)) {
    if (key.toUpperCase() === "PATH") delete wslBaseEnv[key];
  }
  const shortUserTemp = join(base, "short-user-temp");
  const canonicalMain = fs.realpathSync.native(main);
  const exactWinCheckoutRoot = `C:\\${"r".repeat(WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("C:\\\\.tmp", "utf8"))}`;
  const overWinCheckoutRoot = `C:\\${"r".repeat(WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("C:\\\\.tmp", "utf8") + 1)}`;
  assert.equal(Buffer.byteLength(`${exactWinCheckoutRoot}\\.tmp`, "utf8"), WINDOWS_FIXTURE_DIRECTORY_BUDGET);
  assert.equal(Buffer.byteLength(`${overWinCheckoutRoot}\\.tmp`, "utf8"), WINDOWS_FIXTURE_DIRECTORY_BUDGET + 1);

  writeExecutableShim(
    "wslpath",
    [
      'if [ "$1" != "-w" ]; then exit 2; fi',
      'case "$2" in',
      '  "$TERMAL_TEST_CANONICAL_ROOT"|"$TERMAL_TEST_CANONICAL_ROOT"/.tmp)',
      '    if [ "$2" = "$TERMAL_TEST_CANONICAL_ROOT" ]; then',
      '      printf "%s\\n" "$TERMAL_TEST_WIN_ROOT"',
      '    else',
      '      printf "%s\\.tmp\\n" "$TERMAL_TEST_WIN_ROOT"',
      '    fi',
      '    ;;',
      '  *) printf "%s\\n" "$TERMAL_TEST_WIN_TESTS" ;;',
      'esac',
    ].join("\n"),
  );

  const makeOptions = (winRoot, budget = "wrapper") => {
    const options = {
      root: main,
      env: {
        ...wslBaseEnv,
        WSL_INTEROP: "1",
        TERMAL_TEST_CARGO: "cargo.exe",
        TERMAL_TEST_USER_TEMP: shortUserTemp,
        TERMAL_TEST_CANONICAL_ROOT: canonicalMain,
        TERMAL_TEST_WIN_ROOT: winRoot,
        TERMAL_TEST_WIN_TESTS: "C:\\t\\termal\\tests",
        PATH: `${shimDir}${delimiter}${inheritedPath}`,
      },
      platform: "linux",
      enforceWindowsFixtureBudget: budget,
    };
    if (process.platform === "win32") {
      options.translateWslPath = (posixPath) => {
        if (posixPath === canonicalMain) return winRoot;
        if (posixPath === join(canonicalMain, ".tmp")) return `${winRoot}\\.tmp`;
        return "C:\\t\\termal\\tests";
      };
    }
    return options;
  };

  for (const budget of ["wrapper", "direct-win32"]) {
    const atLimit = prepareLauncherTestTemp(makeOptions(exactWinCheckoutRoot, budget));
    assert.equal(cleanupLauncherTestTemp(atLimit, { removeRunRoot: true }).removed, true);

    assert.throws(
      () => prepareLauncherTestTemp(makeOptions(overWinCheckoutRoot, budget)),
      (error) => {
        assert.match(error.message, /Windows Rust fixture directory budget exceeded/u);
        assert.match(error.message, new RegExp(`${WINDOWS_FIXTURE_DIRECTORY_BUDGET + 1} bytes > ${WINDOWS_FIXTURE_DIRECTORY_BUDGET} bytes`, "u"));
        assert.ok(error.message.includes(`${overWinCheckoutRoot}\\.tmp`), error.message);
        assert.match(error.message, /shallower checkout/u);
        return true;
      },
    );
  }
  assert.equal(existsSync(join(main, ".tmp")), false, "refusal must not create checkout .tmp");

  // An existing plain checkout .tmp directory is measured directly, and a
  // symlinked .tmp is rejected as a non-plain directory.
  mkdirSync(join(main, ".tmp"));
  const existingFit = prepareLauncherTestTemp(makeOptions(exactWinCheckoutRoot, "wrapper"));
  assert.equal(cleanupLauncherTestTemp(existingFit, { removeRunRoot: true }).removed, true);
  assert.throws(
    () => prepareLauncherTestTemp(makeOptions(overWinCheckoutRoot, "wrapper")),
    /Windows Rust fixture directory budget exceeded for repository-local fixtures/u,
  );
  rmSync(join(main, ".tmp"), { recursive: true, force: true });

  const linkTarget = join(base, "short-link-target");
  mkdirSync(linkTarget, { recursive: true });
  symlinkSync(linkTarget, join(main, ".tmp"), process.platform === "win32" ? "junction" : "dir");
  assert.throws(
    () => prepareLauncherTestTemp(makeOptions(exactWinCheckoutRoot, "wrapper")),
    /not a plain directory/u,
  );
  rmSync(join(main, ".tmp"), { recursive: false });

  // Native Linux cargo skips the Windows repository-local checkout budget.
  const nativeLinux = prepareLauncherTestTemp({
    ...makeOptions(overWinCheckoutRoot, "wrapper"),
    resolvedCargo: "/usr/bin/cargo",
  });
  assert.equal(cleanupLauncherTestTemp(nativeLinux, { removeRunRoot: true }).removed, true);
});

test("checkWindowsRepositoryFixtureDirectoryBudget validates budget parsing and normalizes Windows verbatim/UNC/UTF-8 paths", (t) => {
  assert.equal(parseWindowsFixtureDirectoryBudget("67\n"), 67);
  for (const invalid of ["0", "-1", "67.5", "\"67\"", "null", "not-json"]) {
    assert.throws(() => parseWindowsFixtureDirectoryBudget(invalid), invalid);
  }

  const exactDriveRoot = `C:\\${"d".repeat(WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("C:\\\\.tmp", "utf8"))}`;
  const overDriveRoot = `${exactDriveRoot}d`;
  assert.equal(Buffer.byteLength(`${exactDriveRoot}\\.tmp`, "utf8"), WINDOWS_FIXTURE_DIRECTORY_BUDGET);
  assert.equal(Buffer.byteLength(`${overDriveRoot}\\.tmp`, "utf8"), WINDOWS_FIXTURE_DIRECTORY_BUDGET + 1);

  assert.doesNotThrow(() => checkWindowsRepositoryFixtureDirectoryBudget(undefined, { canonicalRootOverride: exactDriveRoot }));
  assert.doesNotThrow(() => checkWindowsRepositoryFixtureDirectoryBudget(undefined, { canonicalRootOverride: `\\\\?\\${exactDriveRoot}` }));
  assert.throws(
    () => checkWindowsRepositoryFixtureDirectoryBudget(undefined, { canonicalRootOverride: overDriveRoot }),
    new RegExp(`${WINDOWS_FIXTURE_DIRECTORY_BUDGET + 1} bytes > ${WINDOWS_FIXTURE_DIRECTORY_BUDGET} bytes`, "u"),
  );
  assert.throws(
    () => checkWindowsRepositoryFixtureDirectoryBudget(undefined, { canonicalRootOverride: `\\\\?\\${overDriveRoot}` }),
    (error) => {
      assert.ok(error.message.includes(`${overDriveRoot}\\.tmp`), error.message);
      assert.ok(!error.message.includes("\\\\?\\"), error.message);
      return true;
    },
  );

  // Verbatim UNC paths normalize \\?\UNC\server\share to \\server\share,
  // matching src/test_support/temp_paths.rs.
  const uncPrefix = "\\\\s\\sh\\";
  const exactUncRoot = `${uncPrefix}${"u".repeat(WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength(`${uncPrefix}\\.tmp`, "utf8"))}`;
  const overUncRoot = `${exactUncRoot}u`;
  assert.equal(Buffer.byteLength(`${exactUncRoot}\\.tmp`, "utf8"), WINDOWS_FIXTURE_DIRECTORY_BUDGET);
  assert.doesNotThrow(() =>
    checkWindowsRepositoryFixtureDirectoryBudget(undefined, {
      canonicalRootOverride: `\\\\?\\UNC\\${exactUncRoot.slice(2)}`,
    }));
  assert.throws(
    () => checkWindowsRepositoryFixtureDirectoryBudget(undefined, {
      canonicalRootOverride: `\\\\?\\UNC\\${overUncRoot.slice(2)}`,
    }),
    (error) => {
      assert.ok(error.message.includes(`${overUncRoot}\\.tmp`), error.message);
      assert.ok(!error.message.includes("\\\\?\\UNC\\"), error.message);
      return true;
    },
  );

  // Multi-byte UTF-8 paths are measured in UTF-8 bytes, not JS UTF-16 code units.
  // "ą" is 2 UTF-8 bytes (1 UTF-16 unit).
  const utf8Pad = WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("C:\\\\.tmp", "utf8") - 2;
  const exactUtf8Root = `C:\\ą${"a".repeat(utf8Pad)}`;
  const overUtf8Root = `C:\\ą${"a".repeat(utf8Pad + 1)}`;
  assert.equal(Buffer.byteLength(`${exactUtf8Root}\\.tmp`, "utf8"), WINDOWS_FIXTURE_DIRECTORY_BUDGET);
  assert.equal(`${overUtf8Root}\\.tmp`.length, WINDOWS_FIXTURE_DIRECTORY_BUDGET);
  assert.equal(Buffer.byteLength(`${overUtf8Root}\\.tmp`, "utf8"), WINDOWS_FIXTURE_DIRECTORY_BUDGET + 1);
  assert.doesNotThrow(() => checkWindowsRepositoryFixtureDirectoryBudget(undefined, { canonicalRootOverride: exactUtf8Root }));
  assert.throws(
    () => checkWindowsRepositoryFixtureDirectoryBudget(undefined, { canonicalRootOverride: overUtf8Root }),
    new RegExp(`${WINDOWS_FIXTURE_DIRECTORY_BUDGET + 1} bytes > ${WINDOWS_FIXTURE_DIRECTORY_BUDGET} bytes`, "u"),
  );

  // Symlinked <checkout>/.tmp is rejected without creating files.
  const scratch = sandbox(t);
  const checkout = join(scratch, "checkout");
  const target = join(scratch, "target");
  mkdirSync(checkout, { recursive: true });
  mkdirSync(target, { recursive: true });
  symlinkSync(target, join(checkout, ".tmp"), process.platform === "win32" ? "junction" : "dir");
  assert.throws(
    () => checkWindowsRepositoryFixtureDirectoryBudget(checkout),
    /not a plain directory/u,
  );
  // Deterministic EACCES on both the translated directory and its `.tmp` lookup
  // must report the original Windows target and remedy without chmod 000.
  const eaccesDir = join(scratch, "eacces-checkout");
  mkdirSync(eaccesDir, { recursive: true });
  const eaccesErr = () => Object.assign(new Error("EACCES: permission denied"), { code: "EACCES" });
  for (const [label, failOnTmp] of [
    ["translated checkout EACCES", false],
    ["translated checkout .tmp EACCES", true],
  ]) {
    assert.throws(
      () => prepareLauncherTestTemp({
        root: checkout,
        repositoryRoots: [{ windowsPath: true, path: "C:\\locked", findManifestUpward: false, stageKind: "direct-win32" }],
        env: { WSL_INTEROP: "1", TERMAL_TEST_CARGO: "cargo.exe", TERMAL_TEST_USER_TEMP: join(scratch, `u-${failOnTmp ? "tmp" : "dir"}`) },
        platform: "linux",
        enforceWindowsFixtureBudget: "direct-win32",
        translateWslPath: (input, _env, direction) => {
          if (direction === "to-posix" && input === "C:\\locked") return eaccesDir;
          return "C:\\t\\termal\\tests";
        },
        fsOps: {
          lstatSync: (p, opts) => {
            if (!failOnTmp && p === eaccesDir) throw eaccesErr();
            if (failOnTmp && p === join(eaccesDir, ".tmp")) throw eaccesErr();
            return fs.lstatSync(p, opts);
          },
          realpathSyncNative: (p) => fs.realpathSync.native(p),
          statSync: (p, opts) => fs.statSync(p, opts),
        },
      }),
      (error) => {
        assert.match(error.message, /C:\\locked/u, `${label}: ${error.message}`);
        assert.match(error.message, /EACCES/u, `${label}: ${error.message}`);
        assert.match(error.message, /mounted and accessible under WSL/u, `${label}: ${error.message}`);
        return true;
      },
      label,
    );
  }
  // Reverse `wslpath -w` failure after `.tmp` inspection must preserve the
  // original Windows target and WSL remedy.
  const reverseFailDir = join(scratch, "reverse-fail-checkout");
  mkdirSync(join(reverseFailDir, ".tmp"), { recursive: true });
  for (const [label, hasTmp] of [
    ["reverse wslpath -w failure with .tmp", true],
    ["reverse wslpath -w failure without .tmp", false],
  ]) {
    if (!hasTmp) rmSync(join(reverseFailDir, ".tmp"), { recursive: true, force: true });
    assert.throws(
      () => prepareLauncherTestTemp({
        root: checkout,
        repositoryRoots: [{ windowsPath: true, path: "C:\\revfail", findManifestUpward: false, stageKind: "direct-win32" }],
        env: { WSL_INTEROP: "1", TERMAL_TEST_CARGO: "cargo.exe", TERMAL_TEST_USER_TEMP: join(scratch, `u-rev-${hasTmp ? "tmp" : "root"}`) },
        platform: "linux",
        enforceWindowsFixtureBudget: "direct-win32",
        translateWslPath: (input, _env, direction) => {
          if (direction === "to-posix" && input === "C:\\revfail") return reverseFailDir;
          if (direction === undefined && (input === fs.realpathSync.native(reverseFailDir) || input === fs.realpathSync.native(join(reverseFailDir, ".tmp")))) {
            throw new Error("simulated wslpath -w failure");
          }
          return "C:\\t\\termal\\tests";
        },
      }),
      (error) => {
        assert.match(error.message, /C:\\revfail/u, `${label}: ${error.message}`);
        assert.match(error.message, /mounted and accessible under WSL/u, `${label}: ${error.message}`);
        return true;
      },
      label,
    );
  }

  // Final WSL `-C` pointing to a regular file (such as `Cargo.toml`) must be
  // rejected as not a directory before upward manifest discovery can walk to
  // its parent directory.
  const fileChdirDir = join(scratch, "file-chdir-checkout");
  mkdirSync(fileChdirDir, { recursive: true });
  const regularManifest = join(fileChdirDir, "Cargo.toml");
  writeFileSync(regularManifest, "[package]\nname = \"regular\"\nversion = \"0.1.0\"\n");
  assert.throws(
    () => prepareLauncherTestTemp({
      root: fileChdirDir,
      repositoryRoots: [{ windowsPath: true, path: "C:\\short\\Cargo.toml", findManifestUpward: true, stageKind: "direct-win32" }],
      env: { WSL_INTEROP: "1", TERMAL_TEST_CARGO: "cargo.exe", TERMAL_TEST_USER_TEMP: join(scratch, "u-file-c") },
      platform: "linux",
      enforceWindowsFixtureBudget: "direct-win32",
      translateWslPath: (input, _env, direction) => {
        if (direction === "to-posix" && input === "C:\\short\\Cargo.toml") return regularManifest;
        return "C:\\t\\termal\\tests";
      },
    }),
    (error) => {
      assert.match(error.message, /C:\\short\\Cargo\.toml/u, error.message);
      assert.match(error.message, /not a directory/u, error.message);
      assert.match(error.message, /mounted and accessible under WSL/u, error.message);
      return true;
    },
  );
});

test("runInTestTemp enforces Windows repository fixture budget on real expanded Cargo argv before spawning Cargo", async (t) => {
  const base = mkdtempSync(join(testTempDirectory(), "run-in-temp-budget-"));
  t.after(() => rmSync(base, { recursive: true, force: true }));
  const overCheckout = join(base, "over-checkout");
  const overSubdir = join(overCheckout, "ui");
  const overPkgLink = join(overCheckout, "pkg-link");
  const exactCheckout = join(base, "exact-checkout");
  const exactSubdir = join(exactCheckout, "ui");
  mkdirSync(overSubdir, { recursive: true });
  mkdirSync(overPkgLink, { recursive: true });
  mkdirSync(exactSubdir, { recursive: true });
  writeFileSync(join(overCheckout, "Cargo.toml"), "[package]\nname = \"over\"\nversion = \"0.1.0\"\n");
  writeFileSync(join(exactCheckout, "Cargo.toml"), "[package]\nname = \"exact\"\nversion = \"0.1.0\"\n");
  const canonicalOverCheckout = fs.realpathSync.native(overCheckout);
  const canonicalOverSubdir = fs.realpathSync.native(overSubdir);
  const canonicalOverPkgLink = fs.realpathSync.native(overPkgLink);
  const canonicalExactCheckout = fs.realpathSync.native(exactCheckout);
  const canonicalExactSubdir = fs.realpathSync.native(exactSubdir);
  const exactWinRoot = `C:\\${"e".repeat(WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("C:\\\\.tmp", "utf8"))}`;
  const overWinRoot = `C:\\${"o".repeat(WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("C:\\\\.tmp", "utf8") + 1)}`;
  const overUiJunctionToExact = `${overWinRoot}\\ui-junc`;
  const exactUiJunctionToOver = `${exactWinRoot}\\ui-junc`;
  const overPkgJunctionToExact = `${overWinRoot}\\pkg-junc`;
  const exactPkgJunctionToOver = `${exactWinRoot}\\pkg-junc`;
  const winFsOps = {
    lstatSync: (p, opts) => {
      if (p === overWinRoot) return fs.lstatSync(canonicalOverCheckout, opts);
      if (p === `${overWinRoot}\\ui` || p === overUiJunctionToExact || p === `${overWinRoot}\\-h`) return fs.lstatSync(canonicalOverSubdir, opts);
      if (p === overPkgJunctionToExact) return fs.lstatSync(canonicalOverPkgLink, opts);
      if (p === exactWinRoot) return fs.lstatSync(canonicalExactCheckout, opts);
      if (p === `${exactWinRoot}\\ui` || p === exactUiJunctionToOver || p === exactPkgJunctionToOver) {
        return fs.lstatSync(canonicalExactSubdir, opts);
      }
      if (p === `${overWinRoot}\\.tmp` || p === `${exactWinRoot}\\.tmp`) {
        throw Object.assign(new Error("ENOENT"), { code: "ENOENT" });
      }
      return fs.lstatSync(p, opts);
    },
    realpathSyncNative: (p) => {
      if (p === canonicalOverCheckout || p === overCheckout || p === overWinRoot) return overWinRoot;
      if (p === canonicalOverSubdir || p === overSubdir || p === `${overWinRoot}\\ui`) return `${overWinRoot}\\ui`;
      if (p === `${overWinRoot}\\-h`) return `${overWinRoot}\\-h`;
      if (p === overUiJunctionToExact) return `${exactWinRoot}\\ui`;
      if (p === exactUiJunctionToOver || p === exactSubdir || p === canonicalExactSubdir) return `${overWinRoot}\\ui`;
      if (p === overPkgJunctionToExact || p === overPkgLink || p === canonicalOverPkgLink) return exactWinRoot;
      if (p === exactPkgJunctionToOver) return overWinRoot;
      if (p === canonicalExactCheckout || p === exactCheckout || p === exactWinRoot) return exactWinRoot;
      return fs.realpathSync.native(p);
    },
    statSync: (p, opts) => {
      if (
        p === `${overWinRoot}\\Cargo.toml` ||
        p === `${overWinRoot}/Cargo.toml` ||
        p === `${exactPkgJunctionToOver}\\Cargo.toml` ||
        p === `${exactPkgJunctionToOver}/Cargo.toml`
      ) {
        return fs.statSync(join(canonicalOverCheckout, "Cargo.toml"), opts);
      }
      if (
        p === `${exactWinRoot}\\Cargo.toml` ||
        p === `${exactWinRoot}/Cargo.toml` ||
        p === `${overPkgJunctionToExact}\\Cargo.toml` ||
        p === `${overPkgJunctionToExact}/Cargo.toml` ||
        p === join(overPkgLink, "Cargo.toml") ||
        p === join(canonicalOverPkgLink, "Cargo.toml")
      ) {
        return fs.statSync(join(canonicalExactCheckout, "Cargo.toml"), opts);
      }
      if (
        p === `${overWinRoot}\\ui\\Cargo.toml` ||
        p === `${overWinRoot}\\ui/Cargo.toml` ||
        p === `${overWinRoot}\\-h\\Cargo.toml` ||
        p === `${overWinRoot}\\-h/Cargo.toml` ||
        p === `${overUiJunctionToExact}\\Cargo.toml` ||
        p === `${overUiJunctionToExact}/Cargo.toml` ||
        p === `${exactUiJunctionToOver}\\Cargo.toml` ||
        p === `${exactUiJunctionToOver}/Cargo.toml` ||
        p === join(exactSubdir, "Cargo.toml") ||
        p === join(canonicalExactSubdir, "Cargo.toml")
      ) {
        throw Object.assign(new Error("ENOENT"), { code: "ENOENT" });
      }
      return fs.statSync(p, opts);
    },
  };
  const userTemp = join(base, "t");
  mkdirSync(userTemp, { recursive: true });
  const witness = join(base, "cargo-started.txt");
  const cwdWitness = join(base, "cargo-cwd.txt");
  const cargoStub = join(base, "cargo.exe");
  if (process.platform === "win32") {
    copyFileSync(process.execPath, cargoStub);
    const witnessScript = [
      `const fs = require('node:fs');`,
      `fs.writeFileSync(${JSON.stringify(witness)}, 'ran');`,
      `fs.writeFileSync(${JSON.stringify(cwdWitness)}, process.cwd());`,
    ].join("\n");
    writeFileSync(join(overCheckout, "test"), witnessScript);
    writeFileSync(join(exactCheckout, "test"), witnessScript);
    writeFileSync(join(exactSubdir, "test"), witnessScript);
    writeFileSync(join(overPkgLink, "test"), witnessScript);
  } else {
    const stubBody = `#!/bin/sh\nprintf ran > ${JSON.stringify(witness)}\npwd > ${JSON.stringify(cwdWitness)}\nexit 0\n`;
    writeFileSync(cargoStub, stubBody);
    chmodSync(cargoStub, 0o755);
  }

  // Real target resolution via fsOps (without canonicalRepoTmpOverride) must
  // exercise collectCargoTargetSteps, resolveWindowsTargetSteps, and upward
  // Cargo.toml discovery for cwd, subdirectory, junction cwd/package targeting,
  // --manifest-path, -C, libtest `-- --no-run`, and renamed Cargo in wrapper mode.
  for (const [label, bin, cargoArgs, cwd, cargoTestWrapper] of [
    ["direct cwd over budget", cargoStub, ["test", "--bin", "termal"], overWinRoot, false],
    ["nested subdir walks upward to over-budget Cargo.toml", cargoStub, ["test", "--bin", "termal"], `${overWinRoot}\\ui`, false],
    ["logical 68-byte ui junction to 67-byte ui walks up to logical 68-byte Cargo.toml", cargoStub, ["test", "--bin", "termal"], overUiJunctionToExact, false],
    ["manifest visible through junction to 68-byte package refuses at canonical 68-byte target", cargoStub, ["test", "--bin", "termal"], exactPkgJunctionToOver, false],
    ["libtest -- --no-run is not Cargo --no-run", cargoStub, ["test", "--", "--no-run"], overWinRoot, false],
    ["libtest -- --help is not Cargo --help", cargoStub, ["test", "--", "--help"], overWinRoot, false],
    ["option value --bin=-h is not Cargo -h", cargoStub, ["test", "--bin=-h"], overWinRoot, false],
    ["optional --bin does not swallow -m over-budget manifest", cargoStub, ["test", "--bin", "-m", `${overWinRoot}\\Cargo.toml`], exactWinRoot, false],
    ["short -m over budget", cargoStub, ["test", "-m", `${overWinRoot}\\Cargo.toml`], exactWinRoot, false],
    ["grouped -qm over budget", cargoStub, ["test", "-qm", `${overWinRoot}\\Cargo.toml`], exactWinRoot, false],
    ["attached -qm<path> over budget", cargoStub, ["test", `-qm${overWinRoot}\\Cargo.toml`], exactWinRoot, false],
    ["expanded --manifest-path over budget", cargoStub, ["test", `--manifest-path=${overWinRoot}\\Cargo.toml`], exactWinRoot, false],
    ["-C over budget", cargoStub, ["+nightly", "-Z", "unstable-options", "-C", overWinRoot, "test"], exactWinRoot, false],
    ["grouped -qC over budget", cargoStub, ["+nightly", "-Z", "unstable-options", "-qC", overWinRoot, "test", "--bin", "termal"], exactWinRoot, false],
    ["attached -qC<dir> over budget", cargoStub, ["+nightly", "-Z", "unstable-options", `-qC${overWinRoot}`, "test", "--bin", "termal"], exactWinRoot, false],
    ["grouped -vZ value boundary with -C= over budget", cargoStub, ["+nightly", "-vZ", "unstable-options", `-C=${overWinRoot}`, "test", "--bin", "termal"], exactWinRoot, false],
    ["-C=-h treats -h as directory operand, not global help", cargoStub, ["+nightly", "-Z", "unstable-options", "-C=-h", "test", "--bin", "termal"], overWinRoot, false],
    ["-qC=-h treats -h as directory operand, not global help", cargoStub, ["+nightly", "-Z", "unstable-options", "-qC=-h", "test", "--bin", "termal"], overWinRoot, false],
    ["post-test -Z overrides global -Z help and refuses 68 B manifest", cargoStub, ["+nightly", "-Z", "help", "test", "-Z", "unstable-options", "--manifest-path", `${overWinRoot}\\Cargo.toml`], exactWinRoot, false],
    ["grouped post-test -qZ overrides global -Z help and refuses 68 B manifest", cargoStub, ["+nightly", "-Z", "help", "test", "-qZunstable-options", "--manifest-path", `${overWinRoot}\\Cargo.toml`], exactWinRoot, false],
    ["global -V before alias t executes tests and refuses 68 B checkout", cargoStub, ["-V", "t", "--bin", "termal"], overWinRoot, false],
    ["global --list before alias t executes tests and refuses 68 B checkout", cargoStub, ["--list", "t", "--bin", "termal"], overWinRoot, false],
    ["global --explain before alias t executes tests and refuses 68 B checkout", cargoStub, ["--explain", "E0308", "t", "--bin", "termal"], overWinRoot, false],
    ["global -Z help before alias t does not skip 68 B checkout", cargoStub, ["+nightly", "-Z", "help", "t", "--bin", "termal"], overWinRoot, false],
    ["renamed Cargo executable in wrapper mode", process.execPath, ["test", "--bin", "termal"], overWinRoot, true],
  ]) {
    await assert.rejects(
      runInTestTemp(bin, cargoArgs, {
        userTemp,
        report: () => {},
        platform: "win32",
        cwd,
        cargoTestWrapper,
        canonicalTestsRootOverride: "C:\\t\\termal\\tests",
        fsOps: winFsOps,
      }),
      (error) => {
        assert.match(error.message, /Windows Rust fixture directory budget exceeded for repository-local fixtures \(68 bytes > 67 bytes/u, `${label}: ${error.message}`);
        assert.ok(error.message.includes(`${overWinRoot}\\.tmp`), `${label}: ${error.message}`);
        assert.match(error.message, /shallower checkout/u, `${label}: ${error.message}`);
        return true;
      },
      label,
    );
    if (bin === cargoStub) {
      assert.equal(existsSync(witness), false, `${label}: Cargo stub must not start`);
    }
  }

  // Allowed junction controls in wrapper runtime:
  // 1) logical 67-byte subdir whose junction resolves to 68-byte subdir (no
  //    manifest in ui) walks up to the logical 67-byte Cargo.toml and passes;
  // 2) junction directly exposing a 67-byte package's Cargo.toml inside a
  //    68-byte checkout canonicalizes the selected package to 67 B and passes.
  for (const [label, allowedCwd] of [
    ["logical 67-byte ui junction to 68-byte ui passes", exactSubdir],
    ["manifest visible through junction to 67-byte package passes", overPkgLink],
  ]) {
    const allowedRes = await runInTestTemp(cargoStub, ["test", "--bin", "termal"], {
      userTemp,
      report: () => {},
      platform: "win32",
      cwd: allowedCwd,
      canonicalTestsRootOverride: "C:\\t\\termal\\tests",
      fsOps: winFsOps,
    });
    assert.equal(allowedRes.exitCode, 0, label);
    assert.equal(existsSync(witness), true, `${label}: Cargo stub must run`);
    rmSync(witness, { force: true });
    rmSync(cwdWitness, { force: true });
  }

  // Over-budget wrapper temp refuses runnable tests (including `-- --no-run`)
  // BEFORE creating new directories under a fresh userTemp root, both with an
  // explicit canonical override and via prospective filesystem measurement.
  const freshOverTemp = join(base, "fresh-over-temp");
  const overTestsRoot = `C:\\${"t".repeat(48)}\\termal\\tests`;
  const freshLongOverTemp = join(base, "u".repeat(WINDOWS_FIXTURE_DIRECTORY_BUDGET));
  for (const [label, cargoArgs, tempTarget, testsOverride] of [
    ["over-budget wrapper temp refuses runnable test", ["test", "--bin", "termal"], freshOverTemp, overTestsRoot],
    ["over-budget wrapper temp refuses libtest -- --no-run", ["test", "--", "--no-run"], freshOverTemp, overTestsRoot],
    ["prospective filesystem over-budget userTemp leaves no created dirs", ["test", "--bin", "termal"], freshLongOverTemp, undefined],
  ]) {
    await assert.rejects(
      runInTestTemp(cargoStub, cargoArgs, {
        userTemp: tempTarget,
        report: () => {},
        platform: "win32",
        cwd: exactWinRoot,
        ...(testsOverride !== undefined ? { canonicalTestsRootOverride: testsOverride } : {}),
        fsOps: winFsOps,
      }),
      (error) => {
        assert.match(error.message, /Windows Rust fixture directory budget exceeded \(/u, `${label}: ${error.message}`);
        assert.doesNotMatch(error.message, /for repository-local fixtures/u, `${label}: ${error.message}`);
        return true;
      },
      label,
    );
    assert.equal(existsSync(witness), false, `${label}: Cargo stub must not start`);
    assert.equal(existsSync(tempTarget), false, `${label}: refused run must not leave created temp directories behind`);
  }

  // On identical over-budget inputs (68 B canonical checkout + over-budget
  // wrapper temp), runnable invocations refuse first on the repository-local
  // `.tmp` budget while early-exit help/info variants skip the repository check
  // and refuse solely on the wrapper temp budget — proving runtime check order
  // without spawning Cargo stub processes.
  for (const [label, cargoArgs] of [
    ["check-order control: runnable test refuses on 68 B repo before over-budget temp", ["test", "--bin", "termal"]],
    ["check-order control: post-test -Z overrides global -Z help and refuses on 68 B repo before temp", ["+nightly", "-Z", "help", "test", "-Z", "unstable-options"]],
  ]) {
    await assert.rejects(
      runInTestTemp(cargoStub, cargoArgs, {
        userTemp: freshOverTemp,
        report: () => {},
        platform: "win32",
        cwd: overWinRoot,
        canonicalTestsRootOverride: overTestsRoot,
        fsOps: winFsOps,
      }),
      (error) => {
        assert.match(error.message, /Windows Rust fixture directory budget exceeded for repository-local fixtures \(68 bytes > 67 bytes/u, `${label}: ${error.message}`);
        assert.ok(error.message.includes(`${overWinRoot}\\.tmp`), `${label}: ${error.message}`);
        return true;
      },
      label,
    );
    assert.equal(existsSync(witness), false, `${label}: Cargo stub must not start`);
    assert.equal(existsSync(freshOverTemp), false, `${label}: refused run must not leave created temp directories behind`);
  }
  for (const [label, cargoArgs] of [
    ["early-exit Cargo test --help skips 68 B repo and refuses solely on wrapper temp", ["test", "--help"]],
    ["early-exit Cargo test -h skips 68 B repo and refuses solely on wrapper temp", ["test", "-h"]],
    ["early-exit grouped Cargo test -qh skips 68 B repo and refuses solely on wrapper temp", ["test", "-qh"]],
    ["early-exit global --help test skips 68 B repo and refuses solely on wrapper temp", ["--help", "test"]],
    ["early-exit global -h test skips 68 B repo and refuses solely on wrapper temp", ["-h", "test"]],
    ["early-exit global -qh test skips 68 B repo and refuses solely on wrapper temp", ["-qh", "test"]],
    ["early-exit global --version test skips 68 B repo and refuses solely on wrapper temp", ["--version", "test"]],
    ["early-exit global -qV test skips 68 B repo and refuses solely on wrapper temp", ["-qV", "test"]],
    ["early-exit global -Z help test skips 68 B repo and refuses solely on wrapper temp", ["-Z", "help", "test"]],
    ["early-exit reverse -Z unstable-options test -Z help skips 68 B repo and refuses solely on wrapper temp", ["+nightly", "-Z", "unstable-options", "test", "-Z", "help"]],
    ["early-exit harness -- -Z does not override global -Z help and refuses solely on wrapper temp", ["+nightly", "-Z", "help", "test", "--", "-Z", "unstable-options"]],
    ["early-exit unconditional -V test is not overridden by post-test -Z and refuses solely on wrapper temp", ["+nightly", "-V", "test", "-Z", "unstable-options"]],
    ["early-exit global -h before alias t skips 68 B repo and refuses solely on wrapper temp", ["-h", "t"]],
    ["early-exit post-alias t -Z help skips 68 B repo and refuses solely on wrapper temp", ["+nightly", "-Z", "unstable-options", "t", "-Z", "help"]],
  ]) {
    await assert.rejects(
      runInTestTemp(cargoStub, cargoArgs, {
        userTemp: freshOverTemp,
        report: () => {},
        platform: "win32",
        cwd: overWinRoot,
        canonicalTestsRootOverride: overTestsRoot,
        fsOps: winFsOps,
      }),
      (error) => {
        assert.match(error.message, /Windows Rust fixture directory budget exceeded \(/u, `${label}: ${error.message}`);
        assert.doesNotMatch(error.message, /for repository-local fixtures/u, `${label}: ${error.message}`);
        assert.ok(error.message.includes(overTestsRoot), `${label}: ${error.message}`);
        assert.match(error.message, /TERMAL_TEST_USER_TEMP/u, `${label}: ${error.message}`);
        return true;
      },
      label,
    );
    assert.equal(existsSync(witness), false, `${label}: Cargo stub must not start`);
    assert.equal(existsSync(freshOverTemp), false, `${label}: refused run must not leave created temp directories behind`);
  }

  // CLI wrapper flag `--termal-cargo-test` is stripped before spawning the child,
  // and passing it with no command exits with usage status 2.
  const cliScriptPath = fileURLToPath(new URL("./test-temp-root.mjs", import.meta.url));
  const argvCapture = join(base, "cli-argv.json");
  const cliPassed = spawnSync(
    process.execPath,
    [
      cliScriptPath,
      "--termal-cargo-test",
      process.execPath,
      "-e",
      `require('node:fs').writeFileSync(${JSON.stringify(argvCapture)}, JSON.stringify(process.argv.slice(1)))`,
      "test",
      "--bin",
      "termal",
    ],
    {
      env: { ...process.env, TERMAL_TEST_USER_TEMP: userTemp },
      encoding: "utf8",
    },
  );
  assert.equal(cliPassed.status, 0, cliPassed.stderr);
  assert.deepEqual(JSON.parse(readFileSync(argvCapture, "utf8")), ["test", "--bin", "termal"]);
  const cliMissingCmd = spawnSync(process.execPath, [cliScriptPath, "--termal-cargo-test"], {
    env: { ...process.env, TERMAL_TEST_USER_TEMP: userTemp },
    encoding: "utf8",
  });
  assert.equal(cliMissingCmd.status, 2);

  // Cargo `--no-run` (before `--`) bypasses BOTH repository and wrapper temp
  // runtime checks, and spawns the child in the supplied cwd.
  const noRunRes = await runInTestTemp(cargoStub, ["test", "--no-run"], {
    userTemp,
    report: () => {},
    platform: "win32",
    cwd: overCheckout,
    canonicalRepoTmpOverride: `${overWinRoot}\\.tmp`,
    canonicalTestsRootOverride: `C:\\${"t".repeat(48)}\\termal\\tests`,
  });
  assert.equal(noRunRes.exitCode, 0);
  assert.equal(existsSync(witness), true, "Cargo --no-run must be allowed to spawn Cargo");
  assert.equal(
    fs.realpathSync.native(readFileSync(cwdWitness, "utf8").trim()),
    canonicalOverCheckout,
    "spawned child must inherit the validated cwd",
  );
  rmSync(witness, { force: true });
  rmSync(cwdWitness, { force: true });

  // One positive early-exit spawn witness proves Cargo launches when wrapper
  // temp fits despite a 68-byte checkout; the remaining early-exit flag
  // spellings are verified without spawning in the check-order table above.
  const helpRes = await runInTestTemp(cargoStub, ["test", "--help"], {
    userTemp,
    report: () => {},
    platform: "win32",
    cwd: overCheckout,
    canonicalRepoTmpOverride: `${overWinRoot}\\.tmp`,
    canonicalTestsRootOverride: "C:\\t\\termal\\tests",
  });
  assert.equal(helpRes.exitCode, 0, "--help");
  assert.equal(existsSync(witness), true, "Cargo --help must be allowed to spawn Cargo");
  rmSync(witness, { force: true });
  rmSync(cwdWitness, { force: true });
  if (process.platform !== "win32") {
    for (const [label, cargoArgs, cwd, extraOpts] of [
      ["grouped -qC exact 67-byte checkout allows spawn", ["+nightly", "-Z", "unstable-options", "-qC", exactWinRoot, "test", "--bin", "termal"], overCheckout, { fsOps: winFsOps }],
      ["attached -qC<dir> exact 67-byte checkout allows spawn", ["+nightly", "-Z", "unstable-options", `-qC${exactWinRoot}`, "test", "--bin", "termal"], overCheckout, { fsOps: winFsOps }],
      ["grouped -vZ with -C exact 67-byte checkout allows spawn", ["+nightly", "-vZunstable-options", `-C${exactWinRoot}`, "test", "--bin", "termal"], overCheckout, { fsOps: winFsOps }],
      ["grouped -qm exact 67-byte manifest allows spawn from 68-byte cwd", ["test", "-qm", `${exactWinRoot}\\Cargo.toml`], overCheckout, { fsOps: winFsOps }],
    ]) {
      const res = await runInTestTemp(cargoStub, cargoArgs, {
        userTemp,
        report: () => {},
        platform: "win32",
        cwd,
        canonicalTestsRootOverride: "C:\\t\\termal\\tests",
        ...extraOpts,
      });
      assert.equal(res.exitCode, 0, label);
      assert.equal(existsSync(witness), true, `${label}: Cargo stub must run`);
      rmSync(witness, { force: true });
      rmSync(cwdWitness, { force: true });
    }
  }

  const nonCargoRes = await runInTestTemp(process.execPath, ["-e", "process.exit(0)"], {
    userTemp,
    report: () => {},
    platform: "win32",
    cwd: overCheckout,
    canonicalRepoTmpOverride: `${overWinRoot}\\.tmp`,
    canonicalTestsRootOverride: `C:\\${"t".repeat(48)}\\termal\\tests`,
  });
  assert.equal(nonCargoRes.exitCode, 0);
});

test("resolveRustWrapperWindowsLayout fits the documented 36/41/43/67 Windows checkout layout and cleans only owned retained runs", (t) => {
  // Documented 36-byte common checkout: .tmp = 41 B, default user temp = 43 B,
  // launcher run root = 67 B. Private repo checkout lives under 41 B .tmp
  // (41 + 15 = 56 B <= 67 B) while wrapper temp reuses the 43 B outer base
  // (43 + 24 = 67 B <= 67 B) with a private run-* per invocation.
  const checkout36 = `C:\\${"c".repeat(33)}`;
  assert.equal(Buffer.byteLength(checkout36, "utf8"), 36);
  const commonTmp41 = `${checkout36}\\.tmp`;
  const outerUserTemp43 = `${commonTmp41}\\t`;
  const outerRunRoot67 = `${outerUserTemp43}\\termal\\tests\\run-123456`;
  assert.equal(Buffer.byteLength(commonTmp41, "utf8"), 41);
  assert.equal(Buffer.byteLength(outerUserTemp43, "utf8"), 43);
  assert.equal(Buffer.byteLength(outerRunRoot67, "utf8"), 67);
  const splitLayout = resolveRustWrapperWindowsLayout({
    testTemp: outerRunRoot67,
    commonRepoTmp: commonTmp41,
    envUserTemp: outerUserTemp43,
    resolvePlainDir: (p) => p,
    resolveValidDir: (p) => p,
    selectShortParent: (roomBytes) => (
      Buffer.byteLength(outerRunRoot67, "utf8") + roomBytes <= WINDOWS_FIXTURE_DIRECTORY_BUDGET
        ? outerRunRoot67
        : commonTmp41
    ),
  });
  assert.equal(splitLayout.fixtureBase, commonTmp41);
  assert.equal(splitLayout.sharedTempBase, outerUserTemp43);
  assert.equal(Buffer.byteLength(`${splitLayout.canonicalFixtureBase}\\wXXXXXX\\r\\.tmp`, "utf8"), 56);
  assert.equal(Buffer.byteLength(`${splitLayout.canonicalTempBase}\\termal\\tests\\run-XXXXXX`, "utf8"), 67);

  // Shorter layout (28 B outer run root) uses the nested private `<root>\t`.
  const shortRunRoot = "C:\\t\\termal\\tests\\run-123456";
  assert.equal(Buffer.byteLength(shortRunRoot, "utf8"), 28);
  const nestedLayout = resolveRustWrapperWindowsLayout({
    testTemp: shortRunRoot,
    commonRepoTmp: "C:\\r\\.tmp",
    envUserTemp: "C:\\t",
    resolvePlainDir: (p) => p,
    resolveValidDir: (p) => p,
    selectShortParent: () => shortRunRoot,
  });
  assert.equal(nestedLayout.fixtureBase, shortRunRoot);
  assert.equal(nestedLayout.sharedTempBase, undefined);
  assert.equal(Buffer.byteLength(`${nestedLayout.canonicalFixtureBase}\\wXXXXXX\\t\\termal\\tests\\run-XXXXXX`, "utf8"), 62);

  // Split-layout cleanup test base selection fits the 67-byte Windows budget
  // both on a tight 36/41/43/67 checkout (reusing the validated 43 B outer
  // `sharedTempBase` -> 67 B run root) and on a shorter parent (allocating a
  // private short base <= 67 B run root).
  const tightCleanupBase = resolveSplitCleanupTestBase({
    platform: "win32",
    testTemp: outerRunRoot67,
    commonRepoTmp: commonTmp41,
    envUserTemp: outerUserTemp43,
    resolvePlainDir: (p) => p,
    resolveValidDir: (p) => p,
    selectShortParent: (roomBytes) => (
      Buffer.byteLength(outerRunRoot67, "utf8") + roomBytes <= WINDOWS_FIXTURE_DIRECTORY_BUDGET
        ? outerRunRoot67
        : commonTmp41
    ),
  });
  assert.equal(tightCleanupBase.usePrivateSandbox, false);
  assert.equal(tightCleanupBase.privateParent, undefined);
  assert.equal(tightCleanupBase.sharedTempBase, outerUserTemp43);
  assert.equal(
    Buffer.byteLength(`${tightCleanupBase.canonicalTempBase}\\termal\\tests\\run-XXXXXX`, "utf8"),
    WINDOWS_FIXTURE_DIRECTORY_BUDGET,
  );
  const shortCleanupBase = resolveSplitCleanupTestBase({
    platform: "win32",
    testTemp: shortRunRoot,
    commonRepoTmp: "C:\\r\\.tmp",
    envUserTemp: "C:\\t",
    resolvePlainDir: (p) => p,
    resolveValidDir: (p) => p,
    selectShortParent: () => shortRunRoot,
  });
  assert.equal(shortCleanupBase.usePrivateSandbox, false);
  assert.equal(shortCleanupBase.privateParent, shortRunRoot);
  assert.equal(shortCleanupBase.sharedTempBase, undefined);
  assert.equal(
    Buffer.byteLength(`${shortCleanupBase.canonicalPrivateParent}\\sXXXXXX\\termal\\tests\\run-XXXXXX`, "utf8"),
    60,
  );

  // Owned retained-run cleanup requires a private per-invocation proof with
  // matching directory/marker identity and dead PIDs, preserving sibling runs,
  // live or leased runs, replaced directories, symlinks, compile cache, and
  // non-run paths.
  const scratch = sandbox(t);
  const sharedBase = join(scratch, "shared-base");
  const productDir = join(sharedBase, "termal");
  const testsDir = join(productDir, "tests");
  const compileCache = join(productDir, "node-compile-cache");
  const ownedRun = join(testsDir, "run-owned1");
  const siblingRun = join(testsDir, "run-sib123");
  const liveRun = join(testsDir, "run-live12");
  const outsideRun = join(scratch, "run-outside");
  for (const dir of [compileCache, ownedRun, siblingRun, liveRun, outsideRun]) {
    mkdirSync(dir, { recursive: true });
  }
  const deadChild = spawnSync(process.execPath, ["-e", "process.exit(0)"]);
  const buildProof = (runDir, { wrapperPid = deadChild.pid, childPid = deadChild.pid } = {}) => {
    const markerPath = join(runDir, ".termal-test-run");
    writeFileSync(markerPath, JSON.stringify({ version: 1, pid: wrapperPid, childPid }));
    const userMeta = fs.statSync(sharedBase, { bigint: true });
    const productMeta = fs.lstatSync(productDir, { bigint: true });
    const testsMeta = fs.lstatSync(testsDir, { bigint: true });
    const runMeta = fs.lstatSync(runDir, { bigint: true });
    const markerMeta = fs.lstatSync(markerPath, { bigint: true });
    return {
      version: 1,
      runRoot: runDir,
      wrapperPid,
      childPid,
      markerDev: markerMeta.dev.toString(),
      markerIno: markerMeta.ino.toString(),
      verifiedPaths: [
        { path: sharedBase, dev: userMeta.dev.toString(), ino: userMeta.ino.toString(), allowAlias: true },
        { path: productDir, dev: productMeta.dev.toString(), ino: productMeta.ino.toString(), allowAlias: false },
        { path: testsDir, dev: testsMeta.dev.toString(), ino: testsMeta.ino.toString(), allowAlias: false },
        { path: runDir, dev: runMeta.dev.toString(), ino: runMeta.ino.toString(), allowAlias: false },
      ],
    };
  };
  const ownedProof = buildProof(ownedRun);
  const liveProof = buildProof(liveRun, { wrapperPid: process.pid, childPid: deadChild.pid });
  const linkedRun = join(testsDir, "run-link1");
  symlinkSync(outsideRun, linkedRun, process.platform === "win32" ? "junction" : "dir");
  assert.equal(removeOwnedRetainedRunRoot(ownedProof, sharedBase), true);
  assert.equal(existsSync(ownedRun), false);
  assert.equal(removeOwnedRetainedRunRoot(liveProof, sharedBase), false);
  assert.equal(existsSync(liveRun), true);
  assert.equal(removeOwnedRetainedRunRoot(compileCache, sharedBase), false);
  assert.equal(removeOwnedRetainedRunRoot(sharedBase, sharedBase), false);
  assert.equal(removeOwnedRetainedRunRoot(linkedRun, sharedBase), false);
  assert.equal(removeOwnedRetainedRunRoot(outsideRun, sharedBase), false);
  assert.equal(existsSync(siblingRun), true);
  assert.equal(existsSync(compileCache), true);
  assert.equal(existsSync(outsideRun), true);

  // `collectOwnedRetainedRun` accepts failed invocations with `status === null`
  // (e.g. signalled) and ignores `status === 0`.
  const nullStatusRun = join(testsDir, "run-nullst");
  mkdirSync(nullStatusRun, { recursive: true });
  const nullProof = buildProof(nullStatusRun);
  const receiptFile = join(scratch, "null-status-receipt.json");
  writeFileSync(receiptFile, JSON.stringify(nullProof));
  const collected = [];
  assert.equal(collectOwnedRetainedRun(receiptFile, 0, collected), false);
  assert.equal(collected.length, 0);
  assert.equal(collectOwnedRetainedRun(receiptFile, null, collected), true);
  assert.equal(collected.length, 1);
  assert.equal(removeOwnedRetainedRunRoot(collected[0], sharedBase), true);
  assert.equal(existsSync(nullStatusRun), false);
});

test("rust wrapper fixture split-layout cleanup ignores forged sibling retention lines on success and failure", async (t) => {
  const scratch = sandbox(t);
  const cleanupLayout = resolveSplitCleanupTestBase();
  let sharedBase;
  if (cleanupLayout.usePrivateSandbox) {
    sharedBase = join(scratch, "shared-temp");
  } else if (cleanupLayout.privateParent) {
    sharedBase = mkdtempSync(join(cleanupLayout.privateParent, "s"));
    t.after(() => rmSync(sharedBase, { recursive: true, force: true }));
  } else {
    assert.ok(
      cleanupLayout.sharedTempBase,
      "expected a budget-valid Windows sharedTempBase for split-layout cleanup test",
    );
    sharedBase = cleanupLayout.sharedTempBase;
  }
  const testsDir = join(sharedBase, "termal", "tests");
  mkdirSync(testsDir, { recursive: true });
  const canonicalTestsDir = stripWinVerbatim(fs.realpathSync.native(testsDir));
  const testCreatedRuns = [];
  const trackTestCreatedRun = (runPath) => {
    const meta = fs.lstatSync(runPath, { bigint: true });
    assert.ok(!meta.isSymbolicLink() && meta.isDirectory(), `expected plain run dir: ${runPath}`);
    testCreatedRuns.push({ path: runPath, dev: meta.dev, ino: meta.ino });
  };
  t.after(() => {
    for (const entry of testCreatedRuns) {
      try {
        const current = fs.lstatSync(entry.path, { bigint: true });
        if (current.isSymbolicLink() || !current.isDirectory()) continue;
        if (current.dev !== entry.dev || current.ino !== entry.ino) continue;
        const canonical = stripWinVerbatim(fs.realpathSync.native(entry.path));
        if (dirname(canonical) !== canonicalTestsDir || !basename(canonical).startsWith("run-")) continue;
        rmSync(entry.path, { recursive: true, force: true });
      } catch {
        // Best-effort cleanup of test-created run directories only.
      }
    }
  });
  const siblingRun = mkdtempSync(join(testsDir, "run-"));
  trackTestCreatedRun(siblingRun);
  // Create a sibling run with a valid marker whose PID is dead.
  const deadChild = spawnSync(process.execPath, ["-e", "process.exit(0)"]);
  writeFileSync(
    join(siblingRun, ".termal-test-run"),
    JSON.stringify({ version: 1, pid: deadChild.pid, childPid: deadChild.pid }),
  );

  const fixture = createRustWrapperFixture(t, { sharedTempBaseOverride: sharedBase });
  // 1. Success run whose stub prints the sibling's retention line on stdout & stderr.
  fixture.writeCargoStub(
    `console.log("Retained failed test run: " + ${JSON.stringify(siblingRun)});\n` +
      `console.error("Retained failed test run: " + ${JSON.stringify(siblingRun)});`,
  );
  const okRes = await fixture.runAsync();
  assert.equal(okRes.status, 0, okRes.stderr);
  fixture.cleanupOwnedRetainedRuns();
  assert.equal(existsSync(siblingRun), true, "success run printing sibling retention line must not delete sibling");

  // 2. Failed run (async & sync) printing sibling retention line cleans only its own run.
  const ownedRunRecord = join(scratch, "owned-run.txt");
  fixture.writeCargoStub(
    `const stubFs = require("node:fs");\n` +
      `stubFs.writeFileSync(${JSON.stringify(ownedRunRecord)}, process.env.TERMAL_TEST_RUN_ROOT ?? "");\n` +
      `console.log("Retained failed test run: " + ${JSON.stringify(siblingRun)});\n` +
      `console.error("Retained failed test run: " + ${JSON.stringify(siblingRun)});\n` +
      `process.exitCode = 2;`,
  );
  const failRes = await fixture.runAsync();
  assert.equal(failRes.status, 2, failRes.stderr);
  const ownedRun = readFileSync(ownedRunRecord, "utf8").trim();
  assert.ok(ownedRun && ownedRun !== siblingRun, `expected distinct owned run root, got ${ownedRun}`);
  assert.equal(existsSync(ownedRun), true, "failed run must retain its own run root before cleanup");
  fixture.cleanupOwnedRetainedRuns();
  assert.equal(existsSync(ownedRun), false, "confirmed owned failed run must be removed by cleanup");
  assert.equal(existsSync(siblingRun), true, "failed run printing sibling retention line must not delete sibling");

  const syncFailRes = fixture.run();
  assert.equal(syncFailRes.status, 2, syncFailRes.stderr);
  const syncOwnedRun = readFileSync(ownedRunRecord, "utf8").trim();
  assert.ok(syncOwnedRun && syncOwnedRun !== siblingRun);
  assert.equal(existsSync(syncOwnedRun), true);
  fixture.cleanupOwnedRetainedRuns();
  assert.equal(existsSync(syncOwnedRun), false);
  assert.equal(existsSync(siblingRun), true);

  // 3. Replaced directory at the owned path (new dev/ino, even with a matching
  // marker) must survive cleanup untouched. Rename the original aside before
  // creating the replacement so its inodes remain allocated and cannot be
  // immediately recycled by the filesystem.
  const replaceRes = await fixture.runAsync();
  assert.equal(replaceRes.status, 2, replaceRes.stderr);
  const replacedRun = readFileSync(ownedRunRecord, "utf8").trim();
  const originalRunMeta = fs.lstatSync(replacedRun, { bigint: true });
  const originalMarker = readFileSync(join(replacedRun, ".termal-test-run"), "utf8");
  const parkedHolder = mkdtempSync(join(testsDir, "run-"));
  trackTestCreatedRun(parkedHolder);
  fs.renameSync(replacedRun, join(parkedHolder, "orig"));
  mkdirSync(replacedRun, { recursive: true });
  const replacedRunMeta = fs.lstatSync(replacedRun, { bigint: true });
  assert.ok(
    replacedRunMeta.dev !== originalRunMeta.dev || replacedRunMeta.ino !== originalRunMeta.ino,
    "replacement directory must have a distinct filesystem identity",
  );
  trackTestCreatedRun(replacedRun);
  writeFileSync(join(replacedRun, ".termal-test-run"), originalMarker);
  writeFileSync(join(replacedRun, "keep.txt"), "replaced");
  fixture.cleanupOwnedRetainedRuns();
  assert.equal(existsSync(join(replacedRun, "keep.txt")), true, "replaced directory must not be deleted by cleanup");
  assert.equal(existsSync(siblingRun), true);

  // 4. An active run lease on the owned failed run must block removal.
  const leasedRes = await fixture.runAsync();
  assert.equal(leasedRes.status, 2, leasedRes.stderr);
  const leasedRun = readFileSync(ownedRunRecord, "utf8").trim();
  trackTestCreatedRun(leasedRun);
  const leasePath = join(leasedRun, `.termal-test-run.lease-${process.pid}-active`);
  writeFileSync(leasePath, JSON.stringify({ version: 1, pid: process.pid }));
  fixture.cleanupOwnedRetainedRuns();
  assert.equal(existsSync(leasedRun), true, "active run lease must prevent owned retained run deletion");
  assert.equal(existsSync(siblingRun), true);
  rmSync(leasePath, { force: true });

  // 5. Parallel `runAsync` invocations keep isolated per-invocation receipts
  // and clean up both owned failed runs without touching the sibling.
  const parallelRecordA = join(scratch, "parallel-a.txt");
  const parallelRecordB = join(scratch, "parallel-b.txt");
  fixture.writeCargoStub(
    `const stubFs = require("node:fs");\n` +
      `if (process.env.RECORD_PATH) stubFs.writeFileSync(process.env.RECORD_PATH, process.env.TERMAL_TEST_RUN_ROOT ?? "");\n` +
      `console.log("Retained failed test run: " + ${JSON.stringify(siblingRun)});\n` +
      `process.exitCode = 2;`,
  );
  const [parA, parB] = await Promise.all([
    fixture.runAsync({ extraEnv: { RECORD_PATH: parallelRecordA } }),
    fixture.runAsync({ extraEnv: { RECORD_PATH: parallelRecordB } }),
  ]);
  assert.equal(parA.status, 2, parA.stderr);
  assert.equal(parB.status, 2, parB.stderr);
  const runA = readFileSync(parallelRecordA, "utf8").trim();
  const runB = readFileSync(parallelRecordB, "utf8").trim();
  assert.ok(runA && runB && runA !== runB && runA !== siblingRun && runB !== siblingRun);
  assert.equal(existsSync(runA), true);
  assert.equal(existsSync(runB), true);
  fixture.cleanupOwnedRetainedRuns();
  assert.equal(existsSync(runA), false);
  assert.equal(existsSync(runB), false);
  assert.equal(existsSync(siblingRun), true);
});

test("windowsFixtureBudgetPlan resolves wrapper roots, quoted manifests, relative stage cwd, -C, and --no-run", () => {
  const root = posixPath.resolve("/repo/short");

  // Direct wrapper script resolves to the script's own repository root.
  assert.deepEqual(
    windowsFixtureBudgetPlan({
      root,
      stages: [{ name: "focused", command: "bash", args: ["C:/deep/worktree/scripts/test-rust.sh", "--bin", "termal"] }],
    }, "linux"),
    {
      mode: "wrapper",
      repositoryRoots: [{
        windowsPath: true,
        path: "C:\\deep\\worktree",
        findManifestUpward: true,
        stageKind: "wrapper",
        interopRoot: "C:\\deep\\worktree",
        interopRootWindows: true,
      }],
      wrapperInteropRoots: [{ windowsPath: true, path: "C:\\deep\\worktree" }],
    },
  );

  // Bounded `-c` preserves quoted paths containing spaces and expands `$@`.
  assert.deepEqual(
    windowsFixtureBudgetPlan({
      root,
      stages: [{
        name: "focused",
        command: "bash.exe",
        args: ["-c", 'exec scripts/test-rust.sh --manifest-path "C:/deep dir/Cargo.toml"'],
      }],
    }, "linux"),
    {
      mode: "wrapper",
      repositoryRoots: [{
        windowsPath: true,
        path: "C:\\deep dir",
        wrapperScriptPath: "scripts/test-rust.sh",
        findManifestUpward: false,
        stageKind: "wrapper",
        interopRoot: root,
      }],
      wrapperInteropRoots: [{ windowsPath: false, path: root, wrapperScriptPath: "scripts/test-rust.sh" }],
    },
  );
  assert.deepEqual(
    windowsFixtureBudgetPlan({
      root,
      stages: [{
        name: "engram-live",
        command: "bash.exe",
        args: ["-c", 'exec scripts/test-rust.sh "$@"', "termal-live", "--manifest-path", "C:/live dir/Cargo.toml"],
      }],
    }, "linux"),
    {
      mode: "wrapper",
      repositoryRoots: [{
        windowsPath: true,
        path: "C:\\live dir",
        wrapperScriptPath: "scripts/test-rust.sh",
        findManifestUpward: false,
        stageKind: "wrapper",
        interopRoot: root,
      }],
      wrapperInteropRoots: [{ windowsPath: false, path: root, wrapperScriptPath: "scripts/test-rust.sh" }],
    },
  );

  // Syntax-check `bash -n` is not an executable wrapper launch; `bash scripts/test-rust.sh --no-run`
  // keeps wrapper temp mode without adding a repository fixture target.
  assert.deepEqual(
    windowsFixtureBudgetPlan({
      root,
      stages: [{ name: "focused", command: "bash", args: ["-n", "scripts/test-rust.sh"] }],
    }, "linux"),
    { mode: false, repositoryRoots: [] },
  );
  assert.deepEqual(
    windowsFixtureBudgetPlan({
      root,
      stages: [{ name: "focused", command: "bash", args: ["scripts/test-rust.sh", "--no-run"] }],
    }, "linux"),
    {
      mode: "wrapper",
      repositoryRoots: [],
      wrapperInteropRoots: [{ windowsPath: false, path: root, wrapperScriptPath: "scripts/test-rust.sh" }],
    },
  );
  assert.deepEqual(
    windowsFixtureBudgetPlan({
      root,
      stages: [{ name: "focused", command: "bash", args: ["scripts/test-rust.sh", "--", "--no-run"] }],
    }, "linux"),
    {
      mode: "wrapper",
      repositoryRoots: [{
        windowsPath: false,
        path: root,
        wrapperScriptPath: "scripts/test-rust.sh",
        findManifestUpward: true,
        stageKind: "wrapper",
        interopRoot: root,
      }],
      wrapperInteropRoots: [{ windowsPath: false, path: root, wrapperScriptPath: "scripts/test-rust.sh" }],
    },
  );

  // Relative stage.cwd and relative `-C` for WSL `cargo.exe` carry ordered Win32
  // steps against the stage's POSIX cwd and request upward Cargo.toml discovery.
  assert.deepEqual(
    windowsFixtureBudgetPlan({
      root,
      stages: [{
        name: "focused",
        cwd: "src",
        command: "cargo.exe",
        args: ["+nightly", "-Z", "unstable-options", "-C", "../ui", "test", "--bin", "termal"],
      }],
    }, "linux"),
    {
      mode: "direct-win32",
      hasDirectWin32: true,
      repositoryRoots: [{
        windowsPath: true,
        path: "../ui",
        windowsBasePosixCwd: posixPath.resolve(root, "src"),
        windowsSteps: [{ kind: "chdir", value: "../ui" }],
        findManifestUpward: true,
        stageKind: "direct-win32",
      }],
    },
  );

  // Direct cargo.exe relative, attached `-C<dir>`, forward-slash-rooted,
  // backslash-rooted, drive-relative, and UNC paths under WSL carry ordered
  // Win32 target steps resolved against the translated Windows stage cwd.
  const backslashPlan = windowsFixtureBudgetPlan({
    root: posixPath.resolve("/mnt/c/short"),
    stages: [
      { name: "manifest", command: "cargo.exe", args: ["test", "--manifest-path", "..\\..\\deep-worktree\\Cargo.toml"] },
      { name: "chdir", command: "cargo.exe", args: ["+nightly", "-Z", "unstable-options", "-C", "..\\other-ui", "test"] },
      { name: "attached-c", command: "cargo.exe", args: ["+nightly", "-Zunstable-options", "-C..\\attached-ui", "test"] },
      { name: "rootrel-slash", command: "cargo.exe", args: ["test", "--manifest-path", "/worktrees/deep/Cargo.toml"] },
      { name: "rootrel-bslash", command: "cargo.exe", args: ["test", "--manifest-path", "\\deep\\Cargo.toml"] },
      { name: "driverel", command: "cargo.exe", args: ["test", "--manifest-path", "C:sub\\Cargo.toml"] },
      { name: "unc-slash", command: "cargo.exe", args: ["test", "--manifest-path", "//server/share/deep/Cargo.toml"] },
    ],
  }, "linux");
  assert.equal(backslashPlan.mode, "direct-win32");
  assert.equal(backslashPlan.repositoryRoots.length, 7);
  for (let i = 0; i < 6; i += 1) {
    assert.equal(backslashPlan.repositoryRoots[i].windowsPath, true, `step ${i}`);
    assert.equal(backslashPlan.repositoryRoots[i].windowsBasePosixCwd, posixPath.resolve("/mnt/c/short"), `step ${i}`);
  }
  assert.deepEqual(backslashPlan.repositoryRoots[0].windowsSteps, [{ kind: "manifest", value: "..\\..\\deep-worktree\\Cargo.toml" }]);
  assert.equal(backslashPlan.repositoryRoots[1].findManifestUpward, true);
  assert.deepEqual(backslashPlan.repositoryRoots[2].windowsSteps, [{ kind: "chdir", value: "..\\attached-ui" }]);
  assert.equal(backslashPlan.repositoryRoots[6].windowsPath, true);
  assert.equal(backslashPlan.repositoryRoots[6].path, "\\\\server\\share\\deep");

  // Ordered `-C` before an absolute `--manifest-path` retains the intermediate
  // `-C` directory for WSL reachability/translation validation while keeping
  // the absolute manifest as the final repository target.
  const orderedChdirPlan = windowsFixtureBudgetPlan({
    root: posixPath.resolve("/mnt/c/short"),
    stages: [{
      name: "ordered-chdir",
      command: "cargo.exe",
      args: ["+nightly", "-Z", "unstable-options", "-C", "D:\\work", "test", "--manifest-path", "C:\\short\\Cargo.toml"],
    }],
  }, "linux");
  assert.equal(orderedChdirPlan.mode, "direct-win32");
  assert.equal(orderedChdirPlan.repositoryRoots.length, 1);
  assert.equal(orderedChdirPlan.repositoryRoots[0].path, "C:\\short");
  assert.deepEqual(orderedChdirPlan.repositoryRoots[0].intermediateChdirs, ["D:\\work"]);

  // Deduplication must keep stages with distinct ordered intermediate `-C`
  // directories even when both target the same absolute manifest, while still
  // deduplicating truly identical validation plans.
  const twoStageChdirPlan = windowsFixtureBudgetPlan({
    root: posixPath.resolve("/mnt/c/short"),
    stages: [
      { name: "plain", command: "cargo.exe", args: ["test", "--manifest-path", "C:\\short\\Cargo.toml"] },
      { name: "bad-chdir", command: "cargo.exe", args: ["+nightly", "-Z", "unstable-options", "-C", "C:\\short\\Cargo.toml", "test", "--manifest-path", "C:\\short\\Cargo.toml"] },
      { name: "dup-bad-chdir", command: "cargo.exe", args: ["+nightly", "-Z", "unstable-options", "-C", "C:\\short\\Cargo.toml", "test", "--manifest-path", "C:\\short\\Cargo.toml"] },
    ],
  }, "linux");
  assert.equal(twoStageChdirPlan.mode, "direct-win32");
  assert.equal(twoStageChdirPlan.repositoryRoots.length, 2);
  assert.equal(twoStageChdirPlan.repositoryRoots[0].intermediateChdirs, undefined);
  assert.deepEqual(twoStageChdirPlan.repositoryRoots[1].intermediateChdirs, ["C:\\short\\Cargo.toml"]);

  // Same-drive vs mismatched-drive relative manifest paths on Win32.
  const win32DriveRelPlan = windowsFixtureBudgetPlan({
    root: "C:\\short",
    stages: [
      { name: "same-drive", command: "cargo.exe", args: ["test", "--manifest-path", "C:sub\\Cargo.toml"] },
      { name: "other-drive", command: "cargo.exe", args: ["test", "--manifest-path", "D:sub\\Cargo.toml"] },
    ],
  }, "win32");
  assert.equal(win32DriveRelPlan.repositoryRoots[0].path, "C:\\short\\sub");
  assert.equal(win32DriveRelPlan.repositoryRoots[0].unresolvedDriveRelative, undefined);
  assert.equal(Boolean(win32DriveRelPlan.repositoryRoots[1].unresolvedDriveRelative), true);

  // Native Windows Git Bash `/c/...` wrapper script and manifest resolve to `C:\...`.
  const msysPlan = windowsFixtureBudgetPlan({
    root: "C:\\t",
    stages: [
      { name: "script", command: "bash.exe", args: ["/c/long-worktree/scripts/test-rust.sh", "--bin", "termal"] },
      { name: "manifest", command: "bash.exe", args: ["/c/short/scripts/test-rust.sh", "--manifest-path", "/c/deep-manifest/Cargo.toml"] },
    ],
  }, "win32");
  assert.equal(msysPlan.mode, "wrapper");
  assert.equal(msysPlan.repositoryRoots.length, 2);
  assert.equal(msysPlan.repositoryRoots[0].windowsPath, true);
  assert.equal(msysPlan.repositoryRoots[0].path, "C:\\long-worktree");
  assert.equal(msysPlan.repositoryRoots[1].windowsPath, true);
  assert.equal(msysPlan.repositoryRoots[1].path, "C:\\deep-manifest");
  assert.equal(msysPlan.repositoryRoots[1].interopRoot, "C:\\short");

  // Simple `env` / `VAR=` prefixes, trailing `2>&1`, and line continuations
  // keep exact launcher wrapper planning.
  const envPrefixPlan = windowsFixtureBudgetPlan({
    root,
    stages: [{ name: "focused", command: "env", args: ["FOO=1", "scripts/test-rust.sh", "--bin", "termal"] }],
  }, "linux");
  assert.equal(envPrefixPlan.mode, "wrapper");
  assert.equal(envPrefixPlan.repositoryRoots.length, 1);
  assert.equal(envPrefixPlan.repositoryRoots[0].path, root);
  assert.deepEqual(envPrefixPlan.repositoryRoots[0].envOverrides?.set, { FOO: "1" });

  const assignPrefixPlan = windowsFixtureBudgetPlan({
    root,
    stages: [{ name: "focused", command: "sh", args: ["-c", "X=1 scripts/test-rust.sh --bin termal"] }],
  }, "linux");
  assert.equal(assignPrefixPlan.mode, "wrapper");
  assert.equal(assignPrefixPlan.repositoryRoots.length, 1);
  assert.equal(assignPrefixPlan.repositoryRoots[0].path, root);
  assert.deepEqual(assignPrefixPlan.repositoryRoots[0].envOverrides?.set, { X: "1" });

  const trailingStderrRedirectPlan = windowsFixtureBudgetPlan({
    root: "C:\\short",
    stages: [{ name: "focused", command: "sh", args: ["-c", "scripts/test-rust.sh --bin termal 2>&1"] }],
  }, "win32");
  assert.equal(trailingStderrRedirectPlan.mode, "wrapper");
  assert.equal(trailingStderrRedirectPlan.repositoryRoots.length, 1);
  assert.equal(trailingStderrRedirectPlan.repositoryRoots[0].path, "C:\\short");

  const lineContinuationPlan = windowsFixtureBudgetPlan({
    root,
    stages: [{ name: "focused", command: "sh", args: ["-c", "scripts/test-rust.sh --bin \\\ntermal"] }],
  }, "linux");
  assert.equal(lineContinuationPlan.mode, "wrapper");
  assert.equal(lineContinuationPlan.repositoryRoots.length, 1);
  assert.equal(lineContinuationPlan.repositoryRoots[0].path, root);

  // Unrecognized prefixes (nice/timeout/bash -O/bash --rcfile) and script-file
  // dispatchers with a `test-rust.sh` operand preserve base `mode: "wrapper"`
  // temp checking without inferring a repository root (real argv is checked by
  // test-temp-root).
  for (const stageSpec of [
    { name: "focused", command: "nice", args: ["scripts/test-rust.sh"] },
    { name: "focused", command: "timeout", args: ["600", "scripts/test-rust.sh"] },
    { name: "focused", command: "bash", args: ["-O", "extglob", "scripts/test-rust.sh"] },
    { name: "focused", command: "bash", args: ["--rcfile", "f", "scripts/test-rust.sh"] },
    { name: "focused", command: "sh", args: ["helper.sh", "scripts/test-rust.sh"] },
    { name: "focused", command: "bash.exe", args: ["scripts/dispatch.sh", "scripts/test-rust.sh"] },
    { name: "focused", command: "bash.exe", args: ["scripts/dispatch.sh", "-c", "scripts/test-rust.sh"] },
    { name: "focused", command: "bash.exe", args: ["scripts/dispatch.sh", "-n", "scripts/test-rust.sh"] },
  ]) {
    const fallbackPlan = windowsFixtureBudgetPlan({ root: "C:\\short", stages: [stageSpec] }, "win32");
    assert.equal(fallbackPlan.mode, "wrapper", JSON.stringify(stageSpec));
    assert.deepEqual(fallbackPlan.repositoryRoots, [], JSON.stringify(stageSpec));
    assert.deepEqual(
      fallbackPlan.wrapperInteropRoots,
      [{ windowsPath: true, path: "C:\\short", barePathLookup: true }],
      JSON.stringify(stageSpec),
    );
  }

  // Shell `-c` bodies (even after unknown shell options like `bash -O extglob`
  // or `bash --rcfile`), unquoted `$@`, unquoted Bash brace/glob expansions,
  // stdin mode, syntax-only checks, and shell option values without a script
  // operand must never trigger static classification or the script-file fallback.
  for (const stageSpec of [
    { name: "focused", command: "bash", args: ["-O", "extglob", "-c", "echo scripts/test-rust.sh"] },
    { name: "focused", command: "bash", args: ["--rcfile", "f", "-c", "echo scripts/test-rust.sh"] },
    { name: "focused", command: "bash", args: ["-O", "extglob", "-c", 'echo "$1"', "_", "scripts/test-rust.sh"] },
    { name: "focused", command: "bash", args: ["-c", "exec scripts/test-rust.sh $@", "wrapper", "--no-run "] },
    { name: "focused", command: "bash", args: ["-c", "exec scripts/test-rust.sh --{no-run,quiet}"] },
    { name: "focused", command: "bash", args: ["-c", "exec scripts/test-rust.sh --bin foo*"] },
    { name: "focused", command: "bash", args: ["-c", "exec scripts/test-rust.sh --bin foo?"] },
    { name: "focused", command: "bash", args: ["-c", "exec scripts/test-rust.sh --bin foo[0]"] },
    { name: "focused", command: "bash.exe", args: ["-s", "--", "scripts/test-rust.sh"] },
    { name: "focused", command: "bash.exe", args: ["-es", "scripts/test-rust.sh"] },
    { name: "focused", command: "bash", args: ["-O", "extglob", "-s", "--", "scripts/test-rust.sh"] },
    { name: "focused", command: "bash", args: ["-n", "scripts/dispatch.sh", "scripts/test-rust.sh"] },
    { name: "focused", command: "bash", args: ["-o", "scripts/test-rust.sh"] },
    { name: "focused", command: "bash", args: ["-o", "scripts/test-rust.sh", "scripts/dispatch.sh", "arg"] },
  ]) {
    const ignoredPlan = windowsFixtureBudgetPlan({ root: "C:\\short", stages: [stageSpec] }, "win32");
    assert.equal(ignoredPlan.mode, false, JSON.stringify(stageSpec));
    assert.deepEqual(ignoredPlan.repositoryRoots, [], JSON.stringify(stageSpec));
  }

  // Quoted or escaped brace/glob characters, direct argv, `-c` combined with
  // `-s`, real script-file flags (`-e`), and positional data passed via
  // standalone `"$@"` remain statically classified.
  for (const stageSpec of [
    { name: "focused", command: "bash", args: ["-c", "exec scripts/test-rust.sh --bin 'foo{a,b}'"] },
    { name: "focused", command: "bash", args: ["-c", 'exec scripts/test-rust.sh --bin "foo*"'] },
    { name: "focused", command: "bash", args: ["-c", "exec scripts/test-rust.sh --bin foo\\*"] },
    { name: "focused", command: "bash", args: ["-c", "exec scripts/test-rust.sh --bin foo\\{a,b\\}"] },
    { name: "focused", command: "bash", args: ["scripts/test-rust.sh", "--bin", "foo*"] },
    { name: "focused", command: "bash", args: ["-c", 'exec scripts/test-rust.sh "$@"', "wrapper", "--bin", "foo{a,b}"] },
    { name: "focused", command: "bash.exe", args: ["-sc", "exec scripts/test-rust.sh"] },
    { name: "focused", command: "bash.exe", args: ["-cs", "exec scripts/test-rust.sh"] },
    { name: "focused", command: "bash.exe", args: ["-e", "scripts/test-rust.sh"] },
  ]) {
    const literalPlan = windowsFixtureBudgetPlan({ root: "C:\\short", stages: [stageSpec] }, "win32");
    assert.equal(literalPlan.mode, "wrapper", JSON.stringify(stageSpec));
    assert.equal(literalPlan.repositoryRoots.length, 1, JSON.stringify(stageSpec));
    assert.equal(literalPlan.repositoryRoots[0].path, "C:\\short", JSON.stringify(stageSpec));
  }

  // Opaque/compound/expanded `-c` scripts (heredoc, `$SEP`, `$MANIFEST_ARG`,
  // dynamic Cargo/PATH, tilde, newlines, comments, compound `--no-run`, and
  // non-test commands mentioning `scripts/test-rust.sh`) are neither guessed nor
  // refused by launcher static planning; real argv is validated by test-temp-root.
  for (const script of [
    "cd sub && scripts/test-rust.sh",
    "cd ui && ../scripts/test-rust.sh --no-run",
    "cd sub\nscripts/test-rust.sh",
    "cat <<'EOF'\nscripts/test-rust.sh\nEOF",
    'exec scripts/test-rust.sh "$SEP" --no-run',
    'exec scripts/test-rust.sh "$MANIFEST_ARG"',
    'TERMAL_TEST_CARGO="$WIN_CARGO" scripts/test-rust.sh; true',
    'TERMAL_TEST_CARGO=/usr/bin/cargo PATH="$PATH" scripts/test-rust.sh',
    'exec ~/deep/scripts/test-rust.sh',
    'echo "scripts/test-rust.sh" && true',
    "true # scripts/test-rust.sh",
  ]) {
    const opaquePlan = windowsFixtureBudgetPlan({
      root,
      stages: [{ name: "focused", command: "sh", args: ["-c", script] }],
    }, "linux");
    assert.equal(opaquePlan.mode, false, script);
    assert.deepEqual(opaquePlan.repositoryRoots, [], script);
  }

  // WSL `env -C` preserves raw ordered POSIX operands (without lexical collapse)
  // in the plan and in `addRoot` deduplication, while plain POSIX `cargo test`
  // keeps its existing lexical path plan. Within one `env` invocation a later
  // `-C` replaces an earlier one (GNU `env` semantics); stacked `env` calls
  // chain in execution order; attached `-CDIR` matches `-C DIR`.
  const wslEnvChdirPlan = windowsFixtureBudgetPlan({
    root,
    stages: [
      { name: "direct-rel", command: "env", args: ["-C", "link/..", "cargo.exe", "test"] },
      { name: "direct-attached", command: "env", args: ["-Clink/..", "cargo.exe", "test"] },
      { name: "direct-single-env-override", command: "env", args: ["-C", "a", "-C", "b", "cargo.exe", "test"] },
      { name: "direct-order-a", command: "env", args: ["-C", "a", "env", "-C", "b", "cargo.exe", "test"] },
      { name: "direct-order-b", command: "env", args: ["-C", "b", "env", "-C", "a", "cargo.exe", "test"] },
      { name: "direct-order-a-dup", command: "env", args: ["-C", "a", "env", "-C", "b", "cargo.exe", "test"] },
      { name: "direct-abs-manifest", command: "env", args: ["-C", "link/..", "cargo.exe", "test", "--manifest-path", "C:\\short\\Cargo.toml"] },
      { name: "direct-plain-abs-manifest", command: "cargo.exe", args: ["test", "--manifest-path", "C:\\short\\Cargo.toml"] },
      { name: "direct-rel-manifest", command: "env", args: ["-C", "link/..", "cargo.exe", "test", "--manifest-path", "sub\\Cargo.toml"] },
    ],
  }, "linux");
  assert.equal(wslEnvChdirPlan.mode, "direct-win32");
  assert.equal(wslEnvChdirPlan.repositoryRoots.length, 7);
  assert.deepEqual(wslEnvChdirPlan.repositoryRoots[0].posixChdirs, ["link/.."]);
  assert.equal(wslEnvChdirPlan.repositoryRoots[0].path, root);
  assert.deepEqual(wslEnvChdirPlan.repositoryRoots[1].posixChdirs, ["b"]);
  assert.deepEqual(wslEnvChdirPlan.repositoryRoots[2].posixChdirs, ["a", "b"]);
  assert.deepEqual(wslEnvChdirPlan.repositoryRoots[3].posixChdirs, ["b", "a"]);
  assert.deepEqual(wslEnvChdirPlan.repositoryRoots[4].posixChdirs, ["link/.."]);
  assert.equal(wslEnvChdirPlan.repositoryRoots[4].posixChdirsBase, root);
  assert.equal(wslEnvChdirPlan.repositoryRoots[4].path, "C:\\short");
  assert.equal(wslEnvChdirPlan.repositoryRoots[5].posixChdirs, undefined);
  assert.equal(wslEnvChdirPlan.repositoryRoots[5].path, "C:\\short");
  assert.deepEqual(wslEnvChdirPlan.repositoryRoots[6].posixChdirs, ["link/.."]);
  assert.equal(wslEnvChdirPlan.repositoryRoots[6].windowsBasePosixCwd, root);
  assert.deepEqual(wslEnvChdirPlan.repositoryRoots[6].windowsSteps, [{ kind: "manifest", value: "sub\\Cargo.toml" }]);

  // On native Win32, recognized MSYS `env -C` converts `/x/...` drive paths
  // for direct Cargo (including attached `-C/c/...`), preserves native Windows
  // paths, and marks ambiguous MSYS POSIX roots (`/tmp/...`) as unresolved
  // without globally rewriting non-`env` Cargo paths.
  const win32EnvPlan = windowsFixtureBudgetPlan({
    root: "C:\\short",
    stages: [
      { name: "msys-drive", command: "env.exe", args: ["-C", "/c/deep", "cargo.exe", "test"] },
      { name: "msys-attached", command: "env", args: ["-C/c/deep", "cargo.exe", "test"] },
      { name: "native-path", command: "env.exe", args: ["-C", "C:\\exact", "cargo.exe", "test"] },
      { name: "ambiguous-msys", command: "env.exe", args: ["-C", "/tmp/deep", "cargo.exe", "test"] },
      { name: "direct-cargo-unrewritten", command: "cargo.exe", args: ["test", "--manifest-path", "/c/deep/Cargo.toml"] },
    ],
  }, "win32");
  assert.equal(win32EnvPlan.mode, "direct-win32");
  assert.equal(win32EnvPlan.repositoryRoots.length, 4);
  assert.equal(win32EnvPlan.repositoryRoots[0].path, "C:\\deep");
  assert.equal(win32EnvPlan.repositoryRoots[0].fromEnvChdir, true);
  assert.equal(win32EnvPlan.repositoryRoots[1].path, "C:\\exact");
  assert.equal(win32EnvPlan.repositoryRoots[1].fromEnvChdir, true);
  assert.equal(win32EnvPlan.repositoryRoots[2].unresolvedEnvChdir?.target, "/tmp/deep");
  assert.equal(win32EnvPlan.repositoryRoots[3].path, "C:\\c\\deep");
  assert.equal(win32EnvPlan.repositoryRoots[3].fromEnvChdir, undefined);

  const wslWrapperEnvChdirPlan = windowsFixtureBudgetPlan({
    root,
    stages: [{ name: "focused", command: "env", args: ["-C", "link/..", "bash", "scripts/test-rust.sh"] }],
  }, "linux");
  assert.equal(wslWrapperEnvChdirPlan.mode, "wrapper");
  assert.equal(wslWrapperEnvChdirPlan.repositoryRoots.length, 1);
  assert.deepEqual(wslWrapperEnvChdirPlan.repositoryRoots[0].posixChdirs, ["link/.."]);
  assert.equal(wslWrapperEnvChdirPlan.repositoryRoots[0].wrapperScriptPath, "scripts/test-rust.sh");
  assert.deepEqual(wslWrapperEnvChdirPlan.wrapperInteropRoots[0].posixChdirs, ["link/.."]);

  const plainPosixEnvChdirPlan = windowsFixtureBudgetPlan({
    root,
    stages: [{ name: "focused", command: "env", args: ["-C", "sub", "cargo", "test"] }],
  }, "linux");
  assert.equal(plainPosixEnvChdirPlan.mode, "direct");
  assert.equal(plainPosixEnvChdirPlan.repositoryRoots.length, 1);
  assert.equal(plainPosixEnvChdirPlan.repositoryRoots[0].path, posixPath.resolve(root, "sub"));
  assert.equal(plainPosixEnvChdirPlan.repositoryRoots[0].posixChdirs, undefined);

  // `env` assignment operands accept non-shell names (such as `app.mode=local`)
  // while preserving `=` in values, reject empty names (`=bad`), and end option
  // parsing for that `env` invocation so a later `-C` does not change cwd
  // (whereas a stacked inner `env -C` still parses its own options).
  const dottedEnvPlan = windowsFixtureBudgetPlan({
    root,
    stages: [{
      name: "focused",
      command: "env",
      args: ["app.mode=a=b", "WSLENV=OTHER", "/mnt/c/tools/cargo.exe", "test"],
    }],
  }, "linux");
  assert.equal(dottedEnvPlan.mode, "direct-win32");
  assert.equal(dottedEnvPlan.repositoryRoots.length, 1);
  assert.equal(dottedEnvPlan.repositoryRoots[0].envOverrides?.set?.["app.mode"], "a=b");
  assert.equal(dottedEnvPlan.repositoryRoots[0].envOverrides?.set?.WSLENV, "OTHER");

  // An empty-name `env` assignment operand (`=bad`, `=a=b`) warns and still
  // executes the following command in uutils `env`; consume it as an
  // assignment (ending option parsing without inserting an empty `""` key)
  // while leaving subsequent assignments, `--`, and execution argv intact.
  const emptyNameStage = {
    name: "focused",
    command: "env",
    args: ["-C", "sub", "--", "=bad", "=a=b", "FOO=x=y", "cargo.exe", "test"],
  };
  const emptyNameEnvPlan = windowsFixtureBudgetPlan({ root, stages: [emptyNameStage] }, "linux");
  assert.equal(emptyNameEnvPlan.mode, "direct-win32");
  assert.equal(emptyNameEnvPlan.repositoryRoots.length, 1);
  assert.deepEqual(emptyNameEnvPlan.repositoryRoots[0].posixChdirs, ["sub"]);
  assert.equal(Object.hasOwn(emptyNameEnvPlan.repositoryRoots[0].envOverrides?.set ?? {}, ""), false);
  assert.equal(emptyNameEnvPlan.repositoryRoots[0].envOverrides?.set?.FOO, "x=y");
  assert.equal(stageUsesDirectWin32Interop(emptyNameStage), true);
  assert.deepEqual(emptyNameStage.args, ["-C", "sub", "--", "=bad", "=a=b", "FOO=x=y", "cargo.exe", "test"]);

  const optionAfterEmptyAssignPlan = windowsFixtureBudgetPlan({
    root,
    stages: [{ name: "focused", command: "env", args: ["=bad", "-C", "/other", "cargo.exe", "test"] }],
  }, "linux");
  assert.equal(optionAfterEmptyAssignPlan.mode, false);
  assert.deepEqual(optionAfterEmptyAssignPlan.repositoryRoots, []);

  const optionAfterAssignPlan = windowsFixtureBudgetPlan({
    root,
    stages: [{ name: "focused", command: "env", args: ["FOO=1", "-C", "/other", "cargo.exe", "test"] }],
  }, "linux");
  assert.equal(optionAfterAssignPlan.mode, false);
  assert.deepEqual(optionAfterAssignPlan.repositoryRoots, []);

  const stackedEnvAfterAssignPlan = windowsFixtureBudgetPlan({
    root,
    stages: [{ name: "focused", command: "env", args: ["FOO=1", "env", "-C", "sub", "cargo.exe", "test"] }],
  }, "linux");
  assert.equal(stackedEnvAfterAssignPlan.mode, "direct-win32");
  assert.equal(stackedEnvAfterAssignPlan.repositoryRoots.length, 1);
  assert.deepEqual(stackedEnvAfterAssignPlan.repositoryRoots[0].posixChdirs, ["sub"]);

  // A lone `-` operand clears the environment even after `--`, after an
  // assignment (`FOO=1 -`), or when repeated, ends option parsing for that
  // `env` invocation (`- -C /other` does not change cwd), and preserves
  // explicit assignments in the same invocation.
  const clearAfterEndOfOptionsPlan = windowsFixtureBudgetPlan({
    root,
    stages: [{
      name: "focused",
      command: "env",
      args: ["-C", "sub", "--", "-", "WSL_INTEROP=1", "/mnt/c/tools/cargo.exe", "test"],
    }],
  }, "linux");
  assert.equal(clearAfterEndOfOptionsPlan.mode, "direct-win32");
  assert.equal(clearAfterEndOfOptionsPlan.repositoryRoots.length, 1);
  assert.deepEqual(clearAfterEndOfOptionsPlan.repositoryRoots[0].posixChdirs, ["sub"]);
  assert.equal(clearAfterEndOfOptionsPlan.repositoryRoots[0].envOverrides?.clear, true);
  assert.equal(clearAfterEndOfOptionsPlan.repositoryRoots[0].envOverrides?.set?.WSL_INTEROP, "1");
  for (const [label, args, expectedOp, expectedVar, secretValue] of [
    ["lone hyphen clear after --", ["-C", "sub", "--", "-", "WSL_INTEROP=1", "/mnt/c/tools/cargo.exe", "test"], /clear/u, /WSLENV/u, undefined],
    ["repeated lone hyphen clear after --", ["-C", "sub", "--", "-", "-", "/mnt/c/tools/cargo.exe", "test"], /clear/u, /WSLENV/u, undefined],
    ["grouped env -iC DIR clear", ["-iC", "sub", "/mnt/c/tools/cargo.exe", "test"], /clear/u, /WSLENV/u, undefined],
    ["grouped env -iCDIR clear", ["-iCsub", "/mnt/c/tools/cargo.exe", "test"], /clear/u, /WSLENV/u, undefined],
    ["clear env -i", ["-i", "-C", "link-exact/..", "/mnt/c/tools/cargo.exe", "test"], /clear/u, /WSLENV/u, undefined],
    ["unset -u WSLENV", ["-u", "WSLENV", "-C", "link-exact/..", "/mnt/c/tools/cargo.exe", "test"], /unset/u, /WSLENV/u, undefined],
    ["assign TERMAL_TEST_USER_TEMP", ["-C", "link-exact/..", "TERMAL_TEST_USER_TEMP=C:\\secret-over", "/mnt/c/tools/cargo.exe", "test"], /assign/u, /TERMAL_TEST_USER_TEMP/u, "secret-over"],
    ["chained env unset TEMP", ["-C", "link-exact/..", "env", "-u", "TEMP", "/mnt/c/tools/cargo.exe", "test"], /unset/u, /\bTEMP\b/u, undefined],
    ["dotted env before WSLENV=OTHER", ["app.mode=local", "WSLENV=OTHER", "/mnt/c/tools/cargo.exe", "test"], /assign/u, /WSLENV/u, "OTHER"],
  ]) {
    const conflictStage = { name: "focused", command: "env", args };
    const conflictPlan = windowsFixtureBudgetPlan({ root, stages: [conflictStage] }, "linux");
    assert.equal(conflictPlan.mode, "direct-win32", label);
    assert.equal(conflictPlan.repositoryRoots.length, 1, label);
    const conflict = wslDirectWin32StageEnvConflict(conflictStage);
    assert.ok(conflict && expectedOp.test(conflict.operation) && expectedVar.test(conflict.variable), `${label}: ${JSON.stringify(conflict)}`);
    const formatted = wslDirectWin32EnvConflictError(conflict);
    assert.match(formatted.message, expectedOp, `${label}: ${formatted.message}`);
    assert.match(formatted.message, expectedVar, `${label}: ${formatted.message}`);
    assert.match(formatted.message, /launcher environment/u, `${label}: ${formatted.message}`);
    if (secretValue) {
      assert.ok(!formatted.message.includes(secretValue), `${label}: error must not echo value ${secretValue}: ${formatted.message}`);
    }
  }

  // Cargo's built-in `t` subcommand alias matches `test` across target, flag,
  // `--no-run`, `--help`, and `--` handling without rewriting argv.
  for (const [label, platform, aliasArgs, testArgs] of [
    ["win32 cargo.exe t --bin termal", "win32", ["t", "--bin", "termal"], ["test", "--bin", "termal"]],
    ["win32 cargo t --no-run", "win32", ["t", "--no-run"], ["test", "--no-run"]],
    ["win32 cargo.exe t --help", "win32", ["t", "--help"], ["test", "--help"]],
    ["win32 cargo.exe t -- --no-run", "win32", ["t", "--", "--no-run"], ["test", "--", "--no-run"]],
    ["wsl cargo.exe +nightly -C ../ui t", "linux", ["+nightly", "-Z", "unstable-options", "-C", "../ui", "t", "--bin", "termal"], ["+nightly", "-Z", "unstable-options", "-C", "../ui", "test", "--bin", "termal"]],
  ]) {
    const baseRoot = platform === "win32" ? "C:\\short" : root;
    const aliasPlan = windowsFixtureBudgetPlan({ root: baseRoot, stages: [{ name: "focused", command: "cargo.exe", args: aliasArgs }] }, platform);
    const testPlan = windowsFixtureBudgetPlan({ root: baseRoot, stages: [{ name: "focused", command: "cargo.exe", args: testArgs }] }, platform);
    assert.deepEqual(aliasPlan, testPlan, label);
  }

  const clearAfterAssignPlan = windowsFixtureBudgetPlan({
    root,
    stages: [{ name: "focused", command: "env", args: ["FOO=1", "-", "cargo.exe", "test"] }],
  }, "linux");
  assert.equal(clearAfterAssignPlan.mode, "direct-win32");
  assert.equal(clearAfterAssignPlan.repositoryRoots.length, 1);
  assert.equal(clearAfterAssignPlan.repositoryRoots[0].envOverrides?.clear, true);
  assert.equal(clearAfterAssignPlan.repositoryRoots[0].envOverrides?.set?.FOO, "1");

  const chdirAfterHyphenPlan = windowsFixtureBudgetPlan({
    root,
    stages: [{ name: "focused", command: "env", args: ["-", "-C", "/other", "cargo.exe", "test"] }],
  }, "linux");
  assert.equal(chdirAfterHyphenPlan.mode, false);
  assert.deepEqual(chdirAfterHyphenPlan.repositoryRoots, []);

  // Grouped short `env` flags (`i`, `u`, `C`) must match their split forms,
  // including when a `-C` or `-u` value starts with another option letter,
  // while missing option values and unsupported flags remain unrecognized.
  for (const [label, groupedArgs, splitArgs] of [
    ["-iC DIR", ["-iC", "sub", "cargo.exe", "test"], ["-i", "-C", "sub", "cargo.exe", "test"]],
    ["-iCDIR", ["-iCsub", "cargo.exe", "test"], ["-i", "-C", "sub", "cargo.exe", "test"]],
    ["-iCufoo (value starts with u)", ["-iCufoo", "cargo.exe", "test"], ["-i", "-C", "ufoo", "cargo.exe", "test"]],
    ["-iu VAR", ["-iu", "FOO", "cargo.exe", "test"], ["-i", "-u", "FOO", "cargo.exe", "test"]],
    ["-iuCNAME (value starts with C)", ["-iuCNAME", "cargo.exe", "test"], ["-i", "-u", "CNAME", "cargo.exe", "test"]],
    ["-ii", ["-ii", "cargo.exe", "test"], ["-i", "-i", "cargo.exe", "test"]],
  ]) {
    const groupedPlan = windowsFixtureBudgetPlan({
      root,
      stages: [{ name: "focused", command: "env", args: groupedArgs }],
    }, "linux");
    const splitPlan = windowsFixtureBudgetPlan({
      root,
      stages: [{ name: "focused", command: "env", args: splitArgs }],
    }, "linux");
    assert.deepEqual(groupedPlan, splitPlan, label);
    assert.equal(groupedPlan.mode, "direct-win32", label);
    assert.equal(groupedPlan.repositoryRoots.length, 1, label);
  }
  for (const [label, invalidArgs] of [
    ["grouped -iC missing value", ["-iC"]],
    ["grouped unsupported -ix", ["-ix", "cargo.exe", "test"]],
  ]) {
    const invalidPlan = windowsFixtureBudgetPlan({
      root,
      stages: [{ name: "focused", command: "env", args: invalidArgs }],
    }, "linux");
    assert.equal(invalidPlan.mode, false, label);
    assert.deepEqual(invalidPlan.repositoryRoots, [], label);
  }

  // Standalone Cargo help (`-h` / `--help` before `--`, not as an option value)
  // skips only repository-local checkout roots while preserving direct/wrapper
  // temporary-directory budget modes; `-- --help` and `--bin -h` still enforce
  // the checkout budget.
  for (const helpFlag of ["--help", "-h"]) {
    const directWinHelpPlan = windowsFixtureBudgetPlan({
      root: "C:\\deep",
      stages: [{ name: "focused", command: "cargo.exe", args: ["test", helpFlag] }],
    }, "win32");
    assert.equal(directWinHelpPlan.mode, "direct-win32", helpFlag);
    assert.deepEqual(directWinHelpPlan.repositoryRoots, [], helpFlag);

    const directPlainHelpPlan = windowsFixtureBudgetPlan({
      root: "C:\\deep",
      stages: [{ name: "focused", command: "cargo", args: ["test", helpFlag] }],
    }, "win32");
    assert.equal(directPlainHelpPlan.mode, "direct", helpFlag);
    assert.deepEqual(directPlainHelpPlan.repositoryRoots, [], helpFlag);

    const wrapperHelpPlan = windowsFixtureBudgetPlan({
      root: "C:\\deep",
      stages: [{ name: "focused", command: "bash", args: ["scripts/test-rust.sh", helpFlag] }],
    }, "win32");
    assert.equal(wrapperHelpPlan.mode, "wrapper", helpFlag);
    assert.deepEqual(wrapperHelpPlan.repositoryRoots, [], helpFlag);
    assert.equal(wrapperHelpPlan.wrapperInteropRoots?.length, 1, helpFlag);
  }

  // Mixed WSL requests combining a Linux-Cargo-pinned wrapper with a direct
  // `cargo.exe test --help`/`-h` stage keep `mode: "wrapper"`, omit any repo
  // root for the help stage, and still set `hasDirectWin32: true` regardless
  // of stage order, whereas `--no-run` does not set `hasDirectWin32`.
  for (const [label, stages] of [
    ["wrapper then cargo.exe --help", [
      { name: "linux-wrapper", command: "env", args: ["TERMAL_TEST_CARGO=cargo", "scripts/test-rust.sh"] },
      { name: "win-help", command: "cargo.exe", args: ["test", "--help"] },
    ]],
    ["cargo.exe --help then wrapper", [
      { name: "win-help", command: "cargo.exe", args: ["test", "--help"] },
      { name: "linux-wrapper", command: "env", args: ["TERMAL_TEST_CARGO=cargo", "scripts/test-rust.sh"] },
    ]],
    ["wrapper then cargo.exe -h", [
      { name: "linux-wrapper", command: "env", args: ["TERMAL_TEST_CARGO=cargo", "scripts/test-rust.sh"] },
      { name: "win-help", command: "cargo.exe", args: ["test", "-h"] },
    ]],
  ]) {
    const mixedHelpPlan = windowsFixtureBudgetPlan({ root, stages }, "linux");
    assert.equal(mixedHelpPlan.mode, "wrapper", label);
    assert.equal(mixedHelpPlan.hasDirectWin32, true, label);
    assert.equal(mixedHelpPlan.repositoryRoots.length, 1, label);
    assert.equal(mixedHelpPlan.repositoryRoots[0].stageKind, "wrapper", label);
  }
  const mixedNoRunPlan = windowsFixtureBudgetPlan({
    root,
    stages: [
      { name: "linux-wrapper", command: "env", args: ["TERMAL_TEST_CARGO=cargo", "scripts/test-rust.sh"] },
      { name: "win-norun", command: "cargo.exe", args: ["test", "--no-run"] },
    ],
  }, "linux");
  assert.equal(mixedNoRunPlan.mode, "wrapper");
  assert.equal(mixedNoRunPlan.hasDirectWin32, undefined);
  assert.equal(mixedNoRunPlan.repositoryRoots.length, 1);
  assert.equal(mixedNoRunPlan.repositoryRoots[0].stageKind, "wrapper");
  for (const [label, cargoArgs] of [
    ["libtest -- --help", ["test", "--", "--help"]],
    ["option value --bin=-h", ["test", "--bin=-h"]],
  ]) {
    const nonHelpPlan = windowsFixtureBudgetPlan({
      root: "C:\\deep",
      stages: [{ name: "focused", command: "cargo.exe", args: cargoArgs }],
    }, "win32");
    assert.equal(nonHelpPlan.mode, "direct-win32", label);
    assert.equal(nonHelpPlan.repositoryRoots.length, 1, label);
  }

  // Direct Cargo argv takes precedence over wrapper stage names (`rust-tests` /
  // `engram-live`) so the stage name never replaces an explicit manifest target
  // with a synthetic wrapper checkout, while preserving wrapper temp-budget
  // mode, `hasDirectWin32`, `--help`/`-h`, and `--no-run` semantics.
  for (const stageName of ["rust-tests", "engram-live"]) {
    const namedDirectWin = windowsFixtureBudgetPlan({
      root,
      stages: [{
        name: stageName,
        command: "cargo.exe",
        args: ["test", "--manifest-path", "C:\\deep\\Cargo.toml"],
      }],
    }, "linux");
    assert.deepEqual(namedDirectWin, {
      mode: "wrapper",
      hasDirectWin32: true,
      repositoryRoots: [{
        windowsPath: true,
        path: "C:\\deep",
        findManifestUpward: false,
        stageKind: "direct-win32",
      }],
    }, `${stageName} direct cargo.exe manifest`);

    const namedDirectEnv = windowsFixtureBudgetPlan({
      root: "C:\\short",
      stages: [{
        name: stageName,
        command: "env",
        args: ["-C", "C:\\deep", "cargo.exe", "test"],
      }],
    }, "win32");
    assert.equal(namedDirectEnv.mode, "wrapper", `${stageName} env -C cargo.exe`);
    assert.equal(namedDirectEnv.hasDirectWin32, true, `${stageName} env -C cargo.exe`);
    assert.equal(namedDirectEnv.wrapperInteropRoots, undefined, `${stageName} env -C cargo.exe`);
    assert.equal(namedDirectEnv.repositoryRoots.length, 1, `${stageName} env -C cargo.exe`);
    assert.equal(namedDirectEnv.repositoryRoots[0].stageKind, "direct-win32", `${stageName} env -C cargo.exe`);
    assert.equal(namedDirectEnv.repositoryRoots[0].path, "C:\\deep", `${stageName} env -C cargo.exe`);

    for (const helpFlag of ["--help", "-h"]) {
      const namedDirectHelp = windowsFixtureBudgetPlan({
        root,
        stages: [{ name: stageName, command: "cargo.exe", args: ["test", helpFlag] }],
      }, "linux");
      assert.deepEqual(namedDirectHelp, {
        mode: "wrapper",
        hasDirectWin32: true,
        repositoryRoots: [],
      }, `${stageName} direct cargo.exe ${helpFlag}`);
    }

    const namedDirectNoRun = windowsFixtureBudgetPlan({
      root,
      stages: [{ name: stageName, command: "cargo.exe", args: ["test", "--no-run"] }],
    }, "linux");
    assert.deepEqual(namedDirectNoRun, {
      mode: "wrapper",
      repositoryRoots: [],
    }, `${stageName} direct cargo.exe --no-run`);

    const namedFallback = windowsFixtureBudgetPlan({
      root,
      stages: [{ name: stageName, command: "custom-runner", args: [] }],
    }, "linux");
    assert.deepEqual(namedFallback, {
      mode: "wrapper",
      repositoryRoots: [{
        windowsPath: false,
        path: root,
        findManifestUpward: false,
        stageKind: "wrapper",
        interopRoot: root,
      }],
      wrapperInteropRoots: [{ windowsPath: false, path: root }],
    }, `${stageName} unrecognized argv fallback`);
  }

  // Bare `test-rust.sh` in command, `shell -c` `exec`, or interpreter script
  // operand position may resolve via `PATH`, so preflight keeps wrapper mode
  // and checks any explicit absolute Windows manifest without guessing a
  // checkout or relative manifest from the caller directory or stage name,
  // while leaving `./test-rust.sh` and `scripts/test-rust.sh` unchanged.
  for (const [label, stageSpec] of [
    ["bare command test-rust.sh", { name: "focused", command: "test-rust.sh", args: ["--bin", "termal"] }],
    ["bash -c exec bare test-rust.sh", { name: "focused", command: "bash", args: ["-c", "exec test-rust.sh --bin termal"] }],
    ["bash -c bare test-rust.sh relative manifest", { name: "focused", command: "bash", args: ["-c", "test-rust.sh --manifest-path ../rel/Cargo.toml"] }],
    ["named rust-tests with bash -c exec bare test-rust.sh", { name: "rust-tests", command: "bash", args: ["-c", "exec test-rust.sh"] }],
    ["interpreter bare script operand sh test-rust.sh", { name: "focused", command: "sh", args: ["test-rust.sh"] }],
  ]) {
    const barePlan = windowsFixtureBudgetPlan({ root: "C:\\deep\\caller\\subdir", stages: [stageSpec] }, "win32");
    assert.equal(barePlan.mode, "wrapper", label);
    assert.deepEqual(barePlan.repositoryRoots, [], label);
    assert.deepEqual(barePlan.wrapperInteropRoots, [{ windowsPath: true, path: "C:\\deep\\caller\\subdir", barePathLookup: true }], label);
  }
  const bareAbsManifestPlan = windowsFixtureBudgetPlan({
    root: "C:\\deep\\caller\\subdir",
    stages: [{ name: "focused", command: "bash", args: ["-c", 'exec test-rust.sh --manifest-path "C:/other/worktree/Cargo.toml"'] }],
  }, "win32");
  assert.equal(bareAbsManifestPlan.mode, "wrapper");
  assert.equal(bareAbsManifestPlan.repositoryRoots.length, 1);
  assert.equal(bareAbsManifestPlan.repositoryRoots[0].path, "C:\\other\\worktree");
  assert.equal(bareAbsManifestPlan.repositoryRoots[0].stageKind, "wrapper");
  assert.equal(bareAbsManifestPlan.repositoryRoots[0].barePathLookup, true);

  const bareMsysManifestPlan = windowsFixtureBudgetPlan({
    root: "C:\\deep\\caller\\subdir",
    stages: [{ name: "focused", command: "bash", args: ["-c", "exec test-rust.sh --manifest-path /d/short/Cargo.toml"] }],
  }, "win32");
  assert.equal(bareMsysManifestPlan.mode, "wrapper");
  assert.equal(bareMsysManifestPlan.repositoryRoots.length, 1);
  assert.equal(bareMsysManifestPlan.repositoryRoots[0].path, "D:\\short");
  assert.equal(bareMsysManifestPlan.repositoryRoots[0].barePathLookup, true);

  const dotSlashWrapperPlan = windowsFixtureBudgetPlan({
    root: "C:\\deep\\caller\\scripts",
    stages: [{ name: "focused", command: "bash", args: ["-c", "exec ./test-rust.sh"] }],
  }, "win32");
  assert.equal(dotSlashWrapperPlan.repositoryRoots.length, 1);
  assert.equal(dotSlashWrapperPlan.repositoryRoots[0].path, "C:\\deep\\caller");

  const interpDotSlashPlan = windowsFixtureBudgetPlan({
    root: "C:\\deep\\caller\\scripts",
    stages: [{ name: "focused", command: "sh", args: ["./test-rust.sh"] }],
  }, "win32");
  assert.equal(interpDotSlashPlan.repositoryRoots.length, 1);
  assert.equal(interpDotSlashPlan.repositoryRoots[0].path, "C:\\deep\\caller");
  assert.equal(Boolean(interpDotSlashPlan.wrapperInteropRoots[0].barePathLookup), false);

  // Recognized MSYS `env` -> native Cargo launches on Win32 convert MSYS
  // `/<drive>/...` operands for Cargo `-C` and `--manifest-path` (with or
  // without `env -C`), leave direct Cargo without `env` and arguments after
  // `--` unconverted, and honor whole-argument `MSYS2_ARG_CONV_EXCL`.
  for (const [label, stageSpec, expectedPath] of [
    [
      "env -C /c/t cargo --manifest-path /d/short/Cargo.toml",
      { name: "focused", command: "env.exe", args: ["-C", "/c/t", "cargo.exe", "test", "--manifest-path", "/d/short/Cargo.toml"] },
      "D:\\short",
    ],
    [
      "env without -C cargo --manifest-path /d/short/Cargo.toml",
      { name: "focused", command: "env.exe", args: ["cargo.exe", "test", "--manifest-path", "/d/short/Cargo.toml"] },
      "D:\\short",
    ],
    [
      "env cargo --manifest-path=/d/short/Cargo.toml",
      { name: "focused", command: "env.exe", args: ["cargo.exe", "test", "--manifest-path=/d/short/Cargo.toml"] },
      "D:\\short",
    ],
    [
      "env cargo -C /d/short test",
      { name: "focused", command: "env.exe", args: ["cargo.exe", "-C", "/d/short", "test"] },
      "D:\\short",
    ],
    [
      "env cargo -C=/d/short test",
      { name: "focused", command: "env.exe", args: ["cargo.exe", "-C=/d/short", "test"] },
      "D:\\short",
    ],
    [
      "env cargo -C/d/short test",
      { name: "focused", command: "env.exe", args: ["cargo.exe", "-C/d/short", "test"] },
      "D:\\short",
    ],
    [
      "env ordered -C /d/base then relative manifest",
      { name: "focused", command: "env.exe", args: ["-C", "/c/t", "cargo.exe", "-C", "/d/base", "test", "--manifest-path", "sub/Cargo.toml"] },
      "D:\\base\\sub",
    ],
    [
      "direct cargo without env keeps native /d/short on C:",
      { name: "focused", command: "cargo.exe", args: ["test", "--manifest-path", "/d/short/Cargo.toml"] },
      "C:\\d\\short",
    ],
    [
      "env does not convert args after --",
      { name: "focused", command: "env.exe", args: ["-C", "/c/t", "cargo.exe", "test", "--", "--manifest-path", "/d/short/Cargo.toml"] },
      "C:\\t",
    ],
    [
      "MSYS2_ARG_CONV_EXCL=* disables conversion",
      { name: "focused", command: "env.exe", args: ["-C", "/c/t", "MSYS2_ARG_CONV_EXCL=*", "cargo.exe", "test", "--manifest-path", "/d/short/Cargo.toml"] },
      "C:\\d\\short",
    ],
    [
      "MSYS2_ARG_CONV_EXCL=--manifest-path= matches whole attached arg",
      { name: "focused", command: "env.exe", args: ["-C", "/c/t", "MSYS2_ARG_CONV_EXCL=--manifest-path=", "cargo.exe", "test", "--manifest-path=/d/short/Cargo.toml"] },
      "C:\\d\\short",
    ],
    [
      "MSYS2_ARG_CONV_EXCL=--manifest-path= does not exclude separate path arg",
      { name: "focused", command: "env.exe", args: ["-C", "/c/t", "MSYS2_ARG_CONV_EXCL=--manifest-path=", "cargo.exe", "test", "--manifest-path", "/d/short/Cargo.toml"] },
      "D:\\short",
    ],
    [
      "MSYS2_ARG_CONV_EXCL=/d/ excludes separate /d/ arg",
      { name: "focused", command: "env.exe", args: ["-C", "/c/t", "MSYS2_ARG_CONV_EXCL=/d/", "cargo.exe", "test", "--manifest-path", "/d/short/Cargo.toml"] },
      "C:\\d\\short",
    ],
    [
      "MSYS2_ARG_CONV_EXCL=/d/ does not exclude whole --manifest-path=/d/ arg",
      { name: "focused", command: "env.exe", args: ["-C", "/c/t", "MSYS2_ARG_CONV_EXCL=/d/", "cargo.exe", "test", "--manifest-path=/d/short/Cargo.toml"] },
      "D:\\short",
    ],
  ]) {
    const msysPlan = windowsFixtureBudgetPlan({ root: "C:\\short", stages: [stageSpec] }, "win32");
    assert.equal(msysPlan.repositoryRoots.length, 1, label);
    assert.equal(msysPlan.repositoryRoots[0].path, expectedPath, label);
  }
});

test("prepareLauncherTestTemp resolves WSL env -C operands physically in execution order without lexical collapse", (t) => {
  if (process.platform === "win32") return;
  const scratch = sandbox(t);
  const shortCheckout = join(scratch, "short");
  const deepCheckout = join(scratch, "deep");
  const deepSub = join(deepCheckout, "sub");
  const shortSub = join(shortCheckout, "sub");
  mkdirSync(deepSub, { recursive: true });
  mkdirSync(shortSub, { recursive: true });
  writeFileSync(join(shortCheckout, "Cargo.toml"), "[package]\nname = \"short\"\nversion = \"0.1.0\"\n");
  writeFileSync(join(deepCheckout, "Cargo.toml"), "[package]\nname = \"deep\"\nversion = \"0.1.0\"\n");
  symlinkSync(deepSub, join(shortCheckout, "link-deep"), "dir");
  symlinkSync(shortSub, join(shortCheckout, "link-short"), "dir");
  const canonicalShort = fs.realpathSync.native(shortCheckout);
  const canonicalDeep = fs.realpathSync.native(deepCheckout);
  const exactWinRoot = `C:\\${"e".repeat(WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("C:\\\\.tmp", "utf8"))}`;
  const overWinRoot = `C:\\${"o".repeat(WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("C:\\\\.tmp", "utf8") + 1)}`;
  const translateWslPath = (input, _env, direction) => {
    if (direction === "to-posix") {
      if (input === exactWinRoot) return canonicalShort;
      if (input === overWinRoot) return canonicalDeep;
      throw new Error(`unexpected to-posix ${input}`);
    }
    if (input === canonicalShort) return exactWinRoot;
    if (input === canonicalDeep) return overWinRoot;
    return "C:\\t\\termal\\tests";
  };
  const baseEnv = { WSL_INTEROP: "1", TERMAL_TEST_CARGO: "cargo.exe" };

  // Relative `link-deep/..` lands in `deepCheckout` (68 B `.tmp`) and refuses.
  assert.throws(
    () => prepareLauncherTestTemp({
      root: shortCheckout,
      repositoryRoots: [{
        windowsPath: false,
        path: shortCheckout,
        posixChdirs: ["link-deep/.."],
        findManifestUpward: true,
        stageKind: "direct-win32",
      }],
      env: { ...baseEnv, TERMAL_TEST_USER_TEMP: join(scratch, "u-rel-over") },
      platform: "linux",
      enforceWindowsFixtureBudget: "direct-win32",
      translateWslPath,
    }),
    /Windows Rust fixture directory budget exceeded for repository-local fixtures \(68 bytes > 67 bytes/u,
  );

  // Absolute step after relative step resets from `/` while still validating
  // the earlier step in execution order.
  const absLinkToDeep = join(shortCheckout, "link-deep");
  assert.throws(
    () => prepareLauncherTestTemp({
      root: shortCheckout,
      repositoryRoots: [{
        windowsPath: false,
        path: shortCheckout,
        posixChdirs: ["sub", `${absLinkToDeep}/..`],
        findManifestUpward: true,
        stageKind: "direct-win32",
      }],
      env: { ...baseEnv, TERMAL_TEST_USER_TEMP: join(scratch, "u-abs-over") },
      platform: "linux",
      enforceWindowsFixtureBudget: "direct-win32",
      translateWslPath,
    }),
    /Windows Rust fixture directory budget exceeded for repository-local fixtures \(68 bytes > 67 bytes/u,
  );

  // Exact 67-byte control passes.
  const exactTemp = prepareLauncherTestTemp({
    root: shortCheckout,
    repositoryRoots: [{
      windowsPath: false,
      path: shortCheckout,
      posixChdirs: ["link-short/.."],
      findManifestUpward: true,
      stageKind: "direct-win32",
    }],
    env: { ...baseEnv, TERMAL_TEST_USER_TEMP: join(scratch, "u-exact") },
    platform: "linux",
    enforceWindowsFixtureBudget: "direct-win32",
    translateWslPath,
  });
  cleanupLauncherTestTemp(exactTemp, { removeRunRoot: true });

  // Under WSL, explicit Windows `-C` passed to `cargo.exe` walks upward over
  // the logical Windows path before canonicalizing the selected package:
  // - no manifest in `ui`: logical 68 -> physical 67 refuses at 68 B; logical
  //   67 -> physical 68 passes at 67 B;
  // - manifest visible directly through the junction: the canonical package
  //   directory governs (68 B refuses, 67 B passes);
  // - ancestor translation failure cites the original Windows target and halts.
  const deepUiJunction = join(deepCheckout, "ui-junc");
  const shortUiJunction = join(shortCheckout, "ui-junc");
  const deepPkgJunction = join(deepCheckout, "pkg-junc");
  const shortPkgJunction = join(shortCheckout, "pkg-junc");
  symlinkSync(shortSub, deepUiJunction, "dir");
  symlinkSync(deepSub, shortUiJunction, "dir");
  symlinkSync(shortCheckout, deepPkgJunction, "dir");
  symlinkSync(deepCheckout, shortPkgJunction, "dir");
  const translateWslJunctionPath = (input, _env, direction) => {
    if (direction === "to-posix") {
      if (input === `${overWinRoot}\\ui-junc`) return deepUiJunction;
      if (input === `${exactWinRoot}\\ui-junc`) return shortUiJunction;
      if (input === `${overWinRoot}\\pkg-junc`) return deepPkgJunction;
      if (input === `${exactWinRoot}\\pkg-junc`) return shortPkgJunction;
      if (input === overWinRoot) return deepCheckout;
      if (input === exactWinRoot) return shortCheckout;
      throw new Error(`unexpected to-posix ${input}`);
    }
    if (input === canonicalShort) return exactWinRoot;
    if (input === canonicalDeep) return overWinRoot;
    return "C:\\t\\termal\\tests";
  };
  for (const [label, winTarget, expectRefuse] of [
    ["WSL explicit -C: logical 68-byte ui junction to 67-byte ui refuses at 68 B", `${overWinRoot}\\ui-junc`, true],
    ["WSL explicit -C: logical 67-byte ui junction to 68-byte ui passes at 67 B", `${exactWinRoot}\\ui-junc`, false],
    ["WSL explicit -C: manifest visible through junction to 67-byte package passes at 67 B", `${overWinRoot}\\pkg-junc`, false],
    ["WSL explicit -C: manifest visible through junction to 68-byte package refuses at 68 B", `${exactWinRoot}\\pkg-junc`, true],
  ]) {
    const plan = windowsFixtureBudgetPlan({
      root: shortCheckout,
      stages: [{ name: "focused", command: "cargo.exe", args: ["+nightly", "-Z", "unstable-options", "-C", winTarget, "test"] }],
    }, "linux");
    assert.equal(plan.mode, "direct-win32", label);
    assert.equal(plan.repositoryRoots.length, 1, label);
    assert.equal(plan.repositoryRoots[0].windowsPath, true, label);
    assert.equal(plan.repositoryRoots[0].path, winTarget, label);
    assert.equal(plan.repositoryRoots[0].findManifestUpward, true, label);
    const caseUserTemp = join(scratch, `u-wsl-junc-${expectRefuse ? "refuse" : "allow"}-${winTarget.slice(0, 1)}${winTarget.endsWith("pkg-junc") ? "pkg" : "ui"}`);
    if (expectRefuse) {
      assert.throws(
        () => prepareLauncherTestTemp({
          root: shortCheckout,
          repositoryRoots: plan.repositoryRoots,
          env: { ...baseEnv, TERMAL_TEST_USER_TEMP: caseUserTemp },
          platform: "linux",
          enforceWindowsFixtureBudget: plan.mode,
          translateWslPath: translateWslJunctionPath,
        }),
        (error) => {
          assert.match(error.message, /Windows Rust fixture directory budget exceeded for repository-local fixtures \(68 bytes > 67 bytes/u, `${label}: ${error.message}`);
          assert.ok(error.message.includes(`${overWinRoot}\\.tmp`), `${label}: ${error.message}`);
          assert.match(error.message, /shallower checkout/u, `${label}: ${error.message}`);
          return true;
        },
        label,
      );
      assert.equal(existsSync(join(caseUserTemp, "termal")), false, `${label}: refusal must precede run setup`);
    } else {
      const prepared = prepareLauncherTestTemp({
        root: shortCheckout,
        repositoryRoots: plan.repositoryRoots,
        env: { ...baseEnv, TERMAL_TEST_USER_TEMP: caseUserTemp },
        platform: "linux",
        enforceWindowsFixtureBudget: plan.mode,
        translateWslPath: translateWslJunctionPath,
      });
      cleanupLauncherTestTemp(prepared, { removeRunRoot: true });
    }
  }
  const failAncestorPlan = windowsFixtureBudgetPlan({
    root: shortCheckout,
    stages: [{ name: "focused", command: "cargo.exe", args: ["+nightly", "-Z", "unstable-options", "-C", `${overWinRoot}\\ui-junc`, "test"] }],
  }, "linux");
  assert.throws(
    () => prepareLauncherTestTemp({
      root: shortCheckout,
      repositoryRoots: failAncestorPlan.repositoryRoots,
      env: { ...baseEnv, TERMAL_TEST_USER_TEMP: join(scratch, "u-wsl-junc-fail-ancestor") },
      platform: "linux",
      enforceWindowsFixtureBudget: failAncestorPlan.mode,
      translateWslPath: (input, _env, direction) => {
        if (direction === "to-posix") {
          if (input === `${overWinRoot}\\ui-junc`) return deepUiJunction;
          throw new Error("simulated ancestor wslpath failure");
        }
        return "C:\\t\\termal\\tests";
      },
    }),
    (error) => {
      assert.ok(error.message.includes(`cannot canonicalize Windows checkout target ${overWinRoot}\\ui-junc`), error.message);
      assert.match(error.message, /simulated ancestor wslpath failure/u, error.message);
      return true;
    },
    "WSL explicit -C ancestor translation failure must cite original target and halt without falling back to physical ancestors",
  );

  // In-process WSL `windowsFixtureBudgetPlan` + `prepareLauncherTestTemp`
  // with injected translation covers equivalent direct Cargo and wrapper
  // spellings without spawning child launcher processes: global value options,
  // libtest `-- --no-run`, forward-slash-rooted, same-drive-relative, drive-root
  // `..` clamping, short Windows junction canonicalization, another worktree's
  // `scripts/test-rust.sh`, and a quoted Windows path containing real spaces.
  const spaceCheckout = join(scratch, "deep dir");
  mkdirSync(spaceCheckout, { recursive: true });
  writeFileSync(join(spaceCheckout, "Cargo.toml"), "[package]\nname = \"spaced\"\nversion = \"0.1.0\"\n");
  const canonicalSpace = fs.realpathSync.native(spaceCheckout);
  const overWinSpaceRoot = `C:\\deep dir\\${"s".repeat(WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("C:\\deep dir\\\\.tmp", "utf8") + 1)}`;
  assert.equal(Buffer.byteLength(`${overWinSpaceRoot}\\.tmp`, "utf8"), WINDOWS_FIXTURE_DIRECTORY_BUDGET + 1);
  const shortManifestJunction = join(scratch, "short-manifest-junc");
  symlinkSync(deepCheckout, shortManifestJunction, "dir");
  const deepWrapperScript = join(deepCheckout, "scripts", "test-rust.sh");
  mkdirSync(join(deepCheckout, "scripts"), { recursive: true });
  writeFileSync(deepWrapperScript, "#!/bin/sh\nexit 0\n");
  const translateWslSpellings = (input, _env, direction) => {
    if (direction === "to-posix") {
      if (input === exactWinRoot) return canonicalShort;
      if (input === overWinRoot) return canonicalDeep;
      if (input === "C:\\worktrees\\deep" || input === "C:/worktrees/deep") return canonicalDeep;
      if (input === `${exactWinRoot}\\deep`) return canonicalDeep;
      if (input === "C:\\long-checkout" || input === "C:/long-checkout") return canonicalDeep;
      if (input === "C:\\t" || input === "C:/t") return shortManifestJunction;
      if (input === overWinSpaceRoot) return canonicalSpace;
      throw new Error(`unexpected to-posix ${input}`);
    }
    if (input === canonicalShort) return exactWinRoot;
    if (input === canonicalDeep) return overWinRoot;
    if (input === canonicalSpace) return overWinSpaceRoot;
    return "C:\\t\\termal\\tests";
  };
  for (const [index, [label, stageRoot, stage, expectedTmp]] of [
    ["WSL global value option --color never refuses 68 B checkout", deepCheckout, { name: "focused", command: "cargo.exe", args: ["--color", "never", "test", "--bin", "termal"] }, `${overWinRoot}\\.tmp`],
    ["WSL libtest -- --no-run refuses 68 B checkout", deepCheckout, { name: "focused", command: "cargo.exe", args: ["test", "--", "--no-run"] }, `${overWinRoot}\\.tmp`],
    ["WSL forward-slash-rooted /worktrees/deep/Cargo.toml resolves against Windows drive C:", shortCheckout, { name: "focused", command: "cargo.exe", args: ["test", "--manifest-path=/worktrees/deep/Cargo.toml"] }, `${overWinRoot}\\.tmp`],
    ["WSL same-drive relative C:deep\\Cargo.toml resolves against Windows stage cwd", shortCheckout, { name: "focused", command: "cargo.exe", args: ["test", "--manifest-path", "C:deep\\Cargo.toml"] }, `${overWinRoot}\\.tmp`],
    ["WSL parent-relative ..\\..\\long-checkout\\Cargo.toml clamps at Windows drive root C:\\", shortCheckout, { name: "focused", command: "cargo.exe", args: ["test", "--manifest-path", "..\\..\\long-checkout\\Cargo.toml"] }, `${overWinRoot}\\.tmp`],
    ["WSL short Windows junction C:\\t\\Cargo.toml canonicalizes to 68 B checkout", shortCheckout, { name: "focused", command: "cargo.exe", args: ["test", "--manifest-path", "C:\\t\\Cargo.toml"] }, `${overWinRoot}\\.tmp`],
    ["WSL wrapper invoking another deeper worktree's scripts/test-rust.sh refuses 68 B checkout", shortCheckout, { name: "focused", command: "/bin/sh", args: [deepWrapperScript] }, `${overWinRoot}\\.tmp`],
    ["WSL wrapper -c quoted --manifest-path with real spaces refuses 68 B checkout", shortCheckout, { name: "focused", command: "/bin/sh", args: ["-c", `exec scripts/test-rust.sh --manifest-path "${overWinSpaceRoot}\\Cargo.toml"`] }, `${overWinSpaceRoot}\\.tmp`],
  ].entries()) {
    const plan = windowsFixtureBudgetPlan({ root: stageRoot, stages: [stage] }, "linux");
    assert.ok(plan.mode === "direct-win32" || plan.mode === "wrapper", `${label}: mode=${plan.mode}`);
    assert.equal(plan.repositoryRoots.length, 1, label);
    const caseUserTemp = join(scratch, `u-wsl-spelling-${index}`);
    assert.throws(
      () => prepareLauncherTestTemp({
        root: stageRoot,
        repositoryRoots: plan.repositoryRoots,
        env: { ...baseEnv, TERMAL_TEST_USER_TEMP: caseUserTemp },
        platform: "linux",
        enforceWindowsFixtureBudget: plan.mode,
        ...(plan.mode === "wrapper" ? { resolvedCargo: "/mnt/c/tools/cargo.exe" } : {}),
        translateWslPath: translateWslSpellings,
      }),
      (error) => {
        assert.match(error.message, /Windows Rust fixture directory budget exceeded for repository-local fixtures \(68 bytes > 67 bytes/u, `${label}: ${error.message}`);
        assert.ok(error.message.includes(expectedTmp), `${label}: ${error.message}`);
        assert.match(error.message, /shallower checkout/u, `${label}: ${error.message}`);
        return true;
      },
      label,
    );
    assert.equal(existsSync(join(caseUserTemp, "termal")), false, `${label}: refusal must precede run setup`);
  }

  // End-to-end `plan + prepare` for `env -C <checkout> '=bad' cargo.exe test`
  // from a differing cwd: targets `<checkout>`, omits empty `""` env key,
  // allows 67 B (with direct-win32 WSL temp forwarding), and refuses 68 B
  // before creating the run directory.
  for (const [label, stageRoot, targetCheckout, expectPass] of [
    ["empty-name env assignment allows 67-byte -C checkout from over-budget cwd", deepCheckout, shortCheckout, true],
    ["empty-name env assignment refuses 68-byte -C checkout from exact cwd", shortCheckout, deepCheckout, false],
  ]) {
    const emptyEnvStage = {
      name: "focused",
      command: "env",
      args: ["-C", targetCheckout, "=bad", "cargo.exe", "test"],
    };
    const emptyEnvPlan = windowsFixtureBudgetPlan({ root: stageRoot, stages: [emptyEnvStage] }, "linux");
    assert.equal(emptyEnvPlan.mode, "direct-win32", label);
    assert.equal(emptyEnvPlan.repositoryRoots.length, 1, label);
    assert.deepEqual(emptyEnvPlan.repositoryRoots[0].posixChdirs, [targetCheckout], label);
    assert.equal(Object.hasOwn(emptyEnvPlan.repositoryRoots[0].envOverrides?.set ?? {}, ""), false, label);
    assert.equal(stageUsesDirectWin32Interop(emptyEnvStage), true, label);
    assert.deepEqual(emptyEnvStage.args, ["-C", targetCheckout, "=bad", "cargo.exe", "test"], label);

    const caseUserTemp = join(scratch, expectPass ? "u-empty-env-exact" : "u-empty-env-over");
    if (expectPass) {
      const prepared = prepareLauncherTestTemp({
        root: stageRoot,
        repositoryRoots: emptyEnvPlan.repositoryRoots,
        env: { ...baseEnv, TERMAL_TEST_USER_TEMP: caseUserTemp },
        platform: "linux",
        enforceWindowsFixtureBudget: emptyEnvPlan.mode,
        translateWslPath,
      });
      assert.ok(prepared.windowsInteropPaths, `${label}: must populate Windows interop temp paths`);
      const winStageEnv = { WSLENV: "FOO/p" };
      applyTestTempEnvironment(winStageEnv, prepared, "linux", { wslWindowsInterop: true });
      assert.equal(winStageEnv.TERMAL_TEST_USER_TEMP, prepared.windowsInteropPaths.userTemp, label);
      assert.equal(winStageEnv.TERMAL_TEST_RUN_ROOT, prepared.windowsInteropPaths.runRoot, label);
      assert.equal(winStageEnv.TEMP, prepared.windowsInteropPaths.runRoot, label);
      assert.equal(winStageEnv.TMP, prepared.windowsInteropPaths.runRoot, label);
      assert.equal(winStageEnv.TMPDIR, prepared.windowsInteropPaths.runRoot, label);
      assert.equal(winStageEnv.NODE_COMPILE_CACHE, prepared.windowsInteropPaths.compileCache, label);
      assert.equal(
        winStageEnv.WSLENV,
        "FOO/p:TERMAL_TEST_USER_TEMP:TERMAL_TEST_RUN_ROOT:TEMP:TMP:TMPDIR:NODE_COMPILE_CACHE",
        label,
      );
      cleanupLauncherTestTemp(prepared, { removeRunRoot: true });
    } else {
      assert.throws(
        () => prepareLauncherTestTemp({
          root: stageRoot,
          repositoryRoots: emptyEnvPlan.repositoryRoots,
          env: { ...baseEnv, TERMAL_TEST_USER_TEMP: caseUserTemp },
          platform: "linux",
          enforceWindowsFixtureBudget: emptyEnvPlan.mode,
          translateWslPath,
        }),
        /Windows Rust fixture directory budget exceeded for repository-local fixtures \(68 bytes > 67 bytes/u,
        label,
      );
      assert.equal(existsSync(join(caseUserTemp, "termal")), false, `${label}: refusal must precede run setup`);
    }
  }

  // Empty, missing, or non-directory operands (even before a valid second step
  // or an absolute short Windows manifest) fail instead of crediting short cwd,
  // and tailor the WSL remedy to the error source (`env -C` POSIX path vs
  // explicit mounted absolute Windows path for `cargo.exe -C` / `--manifest-path`).
  for (const [label, target, remedyPattern, forbiddenPattern] of [
    ["empty env -C operand", { windowsPath: false, path: shortCheckout, posixChdirs: [""], findManifestUpward: true, stageKind: "direct-win32" }, /WSL POSIX path/u, /pass its WSL path/u],
    ["missing first step before valid absolute step", { windowsPath: false, path: shortCheckout, posixChdirs: ["no-such-dir", canonicalShort], findManifestUpward: true, stageKind: "direct-win32" }, /WSL POSIX path/u, /pass its WSL path/u],
    ["missing dir/.. before absolute short manifest", { windowsPath: true, path: exactWinRoot, posixChdirsBase: shortCheckout, posixChdirs: ["missing/.."], findManifestUpward: false, stageKind: "direct-win32" }, /WSL POSIX path/u, /pass its WSL path/u],
    ["missing env -C with relative Windows step", { windowsPath: true, path: "Cargo.toml", windowsBasePosixCwd: shortCheckout, posixChdirs: ["missing-dir"], windowsSteps: [{ kind: "manifest", value: "Cargo.toml" }], findManifestUpward: false, stageKind: "direct-win32" }, /WSL POSIX path/u, /failed to translate stage working directory/u],
    ["unmounted explicit Windows manifest", { windowsPath: true, path: "Z:\\deep", findManifestUpward: false, stageKind: "direct-win32" }, /absolute Windows path on a mounted drive/u, /pass its WSL path/u],
    ["unmounted intermediate cargo -C", { windowsPath: true, path: exactWinRoot, intermediateChdirs: ["Z:\\deep"], findManifestUpward: false, stageKind: "direct-win32" }, /absolute Windows path on a mounted drive/u, /pass its WSL path/u],
  ]) {
    assert.throws(
      () => prepareLauncherTestTemp({
        root: shortCheckout,
        repositoryRoots: [target],
        env: { ...baseEnv, TERMAL_TEST_USER_TEMP: join(scratch, `u-bad-${label.replaceAll(/\W+/gu, "-")}`) },
        platform: "linux",
        enforceWindowsFixtureBudget: "direct-win32",
        translateWslPath,
      }),
      (error) => {
        assert.match(error.message, /cannot canonicalize Windows checkout target/u, `${label}: ${error.message}`);
        assert.match(error.message, remedyPattern, `${label}: ${error.message}`);
        assert.doesNotMatch(error.message, forbiddenPattern, `${label}: ${error.message}`);
        return true;
      },
      label,
    );
  }

  // Wrapper `scripts/test-rust.sh:11` uses logical `cd "$(dirname "$0")/.."`
  // after `env -C` has resolved physically: a 67-byte checkout whose
  // `scripts-alias` points into a 68-byte checkout's `scripts/` must match
  // shell `cd` and pass, while the inverse (68-byte checkout with an alias to
  // 67-byte `scripts/`) must refuse before Cargo starts.
  mkdirSync(join(shortCheckout, "scripts"), { recursive: true });
  mkdirSync(join(deepCheckout, "scripts"), { recursive: true });
  writeFileSync(join(shortCheckout, "scripts", "test-rust.sh"), "#!/bin/sh\nexit 0\n");
  writeFileSync(join(deepCheckout, "scripts", "test-rust.sh"), "#!/bin/sh\nexit 0\n");
  symlinkSync(join(deepCheckout, "scripts"), join(shortCheckout, "scripts-alias"), "dir");
  symlinkSync(join(shortCheckout, "scripts"), join(deepCheckout, "scripts-alias"), "dir");
  const shellLogicalExact = spawnSync(
    "/bin/sh",
    ["-c", 'CDPATH= cd "$(dirname "$0")/.." && pwd', "scripts-alias/test-rust.sh"],
    { cwd: shortCheckout, encoding: "utf8" },
  );
  assert.equal(shellLogicalExact.status, 0, shellLogicalExact.stderr);
  assert.equal(fs.realpathSync.native(shellLogicalExact.stdout.trim()), canonicalShort);
  const shellLogicalDeep = spawnSync(
    "/bin/sh",
    ["-c", 'CDPATH= cd "$(dirname "$0")/.." && pwd', "scripts-alias/test-rust.sh"],
    { cwd: deepCheckout, encoding: "utf8" },
  );
  assert.equal(shellLogicalDeep.status, 0, shellLogicalDeep.stderr);
  assert.equal(fs.realpathSync.native(shellLogicalDeep.stdout.trim()), canonicalDeep);

  const exactAliasPlan = windowsFixtureBudgetPlan({
    root: scratch,
    stages: [{ name: "focused", command: "env", args: ["-C", shortCheckout, "/bin/sh", "scripts-alias/test-rust.sh"] }],
  }, "linux");
  const exactAliasTemp = prepareLauncherTestTemp({
    root: scratch,
    repositoryRoots: exactAliasPlan.repositoryRoots,
    wrapperInteropRoots: exactAliasPlan.wrapperInteropRoots,
    env: { ...baseEnv, TERMAL_TEST_USER_TEMP: join(scratch, "u-wrapper-alias-exact") },
    platform: "linux",
    enforceWindowsFixtureBudget: exactAliasPlan.mode,
    resolvedCargo: "cargo.exe",
    translateWslPath,
  });
  cleanupLauncherTestTemp(exactAliasTemp, { removeRunRoot: true });

  const overAliasPlan = windowsFixtureBudgetPlan({
    root: scratch,
    stages: [{ name: "focused", command: "env", args: ["-C", deepCheckout, "/bin/sh", "scripts-alias/test-rust.sh"] }],
  }, "linux");
  assert.throws(
    () => prepareLauncherTestTemp({
      root: scratch,
      repositoryRoots: overAliasPlan.repositoryRoots,
      wrapperInteropRoots: overAliasPlan.wrapperInteropRoots,
      env: { ...baseEnv, TERMAL_TEST_USER_TEMP: join(scratch, "u-wrapper-alias-over") },
      platform: "linux",
      enforceWindowsFixtureBudget: overAliasPlan.mode,
      resolvedCargo: "cargo.exe",
      translateWslPath,
    }),
    /Windows Rust fixture directory budget exceeded for repository-local fixtures \(68 bytes > 67 bytes/u,
  );

  // Automatic WSL wrapper Cargo selection reproduces `scripts/test-rust.sh`'s
  // logical `repo_root` check: after resolving `env -C` physically, a logical
  // alias outside `/mnt/<drive>/` pointing to an over-budget `/mnt/c/...`
  // checkout selects Linux Cargo and passes with both binaries on `PATH`, while
  // physical `env -C` into the alias or explicit `TERMAL_TEST_CARGO=cargo.exe`
  // still selects Windows Cargo and refuses the canonical 68-byte checkout.
  const autoShimDir = join(scratch, "auto-cargo-shims");
  mkdirSync(autoShimDir, { recursive: true });
  for (const binName of ["cargo", "cargo.exe"]) {
    const binPath = join(autoShimDir, binName);
    writeFileSync(binPath, "#!/bin/sh\nexit 0\n");
    chmodSync(binPath, 0o755);
  }
  const nonMntParent = join(scratch, "non-mnt-parent");
  mkdirSync(nonMntParent, { recursive: true });
  const checkoutAlias = join(nonMntParent, "checkout-alias");
  symlinkSync(deepCheckout, checkoutAlias, "dir");
  const canonicalNonMntParent = fs.realpathSync.native(nonMntParent);
  const virtualMountedDeep = "/mnt/c/very/deep/checkout";
  const mapVirtualDeep = (targetPath) => (
    targetPath === virtualMountedDeep
      ? canonicalDeep
      : (targetPath.startsWith(`${virtualMountedDeep}/`)
        ? `${canonicalDeep}${targetPath.slice(virtualMountedDeep.length)}`
        : targetPath)
  );
  const aliasFsOps = {
    realpathSyncNative: (targetPath) => {
      const resolved = fs.realpathSync.native(mapVirtualDeep(targetPath));
      if (resolved === canonicalDeep) return virtualMountedDeep;
      return resolved;
    },
    statSync: (targetPath) => fs.statSync(mapVirtualDeep(targetPath)),
    lstatSync: (targetPath, options) => fs.lstatSync(mapVirtualDeep(targetPath), options),
  };
  const aliasTranslateWslPath = (input, envArg, direction) => {
    if (input === virtualMountedDeep) return overWinRoot;
    return translateWslPath(input, envArg, direction);
  };
  const autoWslEnv = {
    WSL_INTEROP: "1",
    PATH: autoShimDir,
    TERMAL_TEST_USER_TEMP: join(scratch, "u-wrapper-logical-alias"),
  };

  const logicalNonMntPlan = windowsFixtureBudgetPlan({
    root: scratch,
    stages: [{ name: "focused", command: "env", args: ["-C", nonMntParent, "/bin/sh", "checkout-alias/scripts/test-rust.sh"] }],
  }, "linux");
  const logicalNonMntTemp = prepareLauncherTestTemp({
    root: scratch,
    repositoryRoots: logicalNonMntPlan.repositoryRoots,
    wrapperInteropRoots: logicalNonMntPlan.wrapperInteropRoots,
    env: autoWslEnv,
    platform: "linux",
    enforceWindowsFixtureBudget: logicalNonMntPlan.mode,
    translateWslPath: aliasTranslateWslPath,
    fsOps: aliasFsOps,
  });
  cleanupLauncherTestTemp(logicalNonMntTemp, { removeRunRoot: true });

  const physicalChdirIntoAliasPlan = windowsFixtureBudgetPlan({
    root: scratch,
    stages: [{ name: "focused", command: "env", args: ["-C", checkoutAlias, "/bin/sh", "scripts/test-rust.sh"] }],
  }, "linux");
  assert.throws(
    () => prepareLauncherTestTemp({
      root: scratch,
      repositoryRoots: physicalChdirIntoAliasPlan.repositoryRoots,
      wrapperInteropRoots: physicalChdirIntoAliasPlan.wrapperInteropRoots,
      env: { ...autoWslEnv, TERMAL_TEST_USER_TEMP: join(scratch, "u-wrapper-phys-alias") },
      platform: "linux",
      enforceWindowsFixtureBudget: physicalChdirIntoAliasPlan.mode,
      translateWslPath: aliasTranslateWslPath,
      fsOps: aliasFsOps,
    }),
    /Windows Rust fixture directory budget exceeded for repository-local fixtures \(68 bytes > 67 bytes/u,
  );

  const explicitPinnedAliasPlan = windowsFixtureBudgetPlan({
    root: scratch,
    stages: [{ name: "focused", command: "/bin/sh", args: [join(checkoutAlias, "scripts", "test-rust.sh")] }],
  }, "linux");
  assert.throws(
    () => prepareLauncherTestTemp({
      root: scratch,
      repositoryRoots: explicitPinnedAliasPlan.repositoryRoots,
      wrapperInteropRoots: explicitPinnedAliasPlan.wrapperInteropRoots,
      env: {
        ...autoWslEnv,
        TERMAL_TEST_CARGO: "cargo.exe",
        TERMAL_TEST_USER_TEMP: join(scratch, "u-wrapper-pinned-alias"),
      },
      platform: "linux",
      enforceWindowsFixtureBudget: explicitPinnedAliasPlan.mode,
      translateWslPath: aliasTranslateWslPath,
      fsOps: aliasFsOps,
    }),
    /Windows Rust fixture directory budget exceeded for repository-local fixtures \(68 bytes > 67 bytes/u,
  );
  assert.equal(canonicalNonMntParent.startsWith("/mnt/"), false);

  // Both `to-windows` and `to-posix` preflight `wslpath` translations (direct
  // and wrapper) must receive the launcher's `env` (and `PATH`), never a child
  // stage's `env PATH=...` override, while `stageEnv` remains used for wrapper
  // interop detection and Cargo lookup.
  const launcherPath = "/launcher/wsl-tools:/usr/bin";
  const observedTranslatorCalls = [];
  const trackingTranslateWslPath = (input, receivedEnv, direction) => {
    observedTranslatorCalls.push({
      direction: direction ?? "to-windows",
      pathEnv: receivedEnv?.PATH,
      input,
    });
    return translateWslPath(input, receivedEnv, direction);
  };
  const directChildPathPlan = windowsFixtureBudgetPlan({
    root: shortCheckout,
    stages: [{
      name: "focused",
      command: "env",
      args: ["PATH=/mnt/c/tools", "/mnt/c/tools/cargo.exe", "test", "--manifest-path", `${exactWinRoot}\\Cargo.toml`],
    }],
  }, "linux");
  const directChildPathTemp = prepareLauncherTestTemp({
    root: shortCheckout,
    repositoryRoots: directChildPathPlan.repositoryRoots,
    wrapperInteropRoots: directChildPathPlan.wrapperInteropRoots,
    env: { ...baseEnv, PATH: launcherPath, TERMAL_TEST_USER_TEMP: join(scratch, "u-child-path-direct") },
    platform: "linux",
    enforceWindowsFixtureBudget: directChildPathPlan.mode,
    translateWslPath: trackingTranslateWslPath,
  });
  cleanupLauncherTestTemp(directChildPathTemp, { removeRunRoot: true });
  assert.ok(observedTranslatorCalls.some((call) => call.direction === "to-posix"), JSON.stringify(observedTranslatorCalls));
  assert.ok(observedTranslatorCalls.some((call) => call.direction === "to-windows"), JSON.stringify(observedTranslatorCalls));
  for (const call of observedTranslatorCalls) {
    assert.equal(call.pathEnv, launcherPath, `direct wslpath ${call.direction} must use launcher PATH: ${JSON.stringify(call)}`);
  }

  observedTranslatorCalls.length = 0;
  const childToolsDir = join(scratch, "child-tools");
  mkdirSync(childToolsDir, { recursive: true });
  const childCargoExe = join(childToolsDir, "cargo.exe");
  writeFileSync(childCargoExe, "#!/bin/sh\nexit 0\n");
  chmodSync(childCargoExe, 0o755);
  const wrapperChildPathPlan = windowsFixtureBudgetPlan({
    root: shortCheckout,
    stages: [{
      name: "focused",
      command: "env",
      args: [`PATH=${childToolsDir}`, "/bin/sh", `${exactWinRoot}\\scripts\\test-rust.sh`],
    }],
  }, "linux");
  const wrapperChildPathTemp = prepareLauncherTestTemp({
    root: shortCheckout,
    repositoryRoots: wrapperChildPathPlan.repositoryRoots,
    wrapperInteropRoots: wrapperChildPathPlan.wrapperInteropRoots,
    env: { ...baseEnv, PATH: launcherPath, TERMAL_TEST_USER_TEMP: join(scratch, "u-child-path-wrapper") },
    platform: "linux",
    enforceWindowsFixtureBudget: wrapperChildPathPlan.mode,
    resolvedCargo: "cargo.exe",
    translateWslPath: trackingTranslateWslPath,
  });
  cleanupLauncherTestTemp(wrapperChildPathTemp, { removeRunRoot: true });
  assert.ok(observedTranslatorCalls.some((call) => call.direction === "to-posix"), JSON.stringify(observedTranslatorCalls));
  assert.ok(observedTranslatorCalls.some((call) => call.direction === "to-windows"), JSON.stringify(observedTranslatorCalls));
  for (const call of observedTranslatorCalls) {
    assert.equal(call.pathEnv, launcherPath, `wrapper wslpath ${call.direction} must use launcher PATH: ${JSON.stringify(call)}`);
  }

  // A `PATH`-only wrapper override must preserve an absolute `resolvedCargo`
  // pin exported by `executeRun` in both directions (Linux `/usr/bin/cargo`
  // stays Linux even when overridden `PATH` has `cargo.exe`; Windows
  // `.../cargo.exe` stays Windows even when overridden `PATH` has only Linux
  // `cargo`), whereas `clear`, `unset TERMAL_TEST_CARGO`, or overriding
  // `TERMAL_TEST_CARGO` evaluates the resulting environment, `WSL_INTEROP`
  // stays an independent condition, and PATH-dependent `resolvedCargo` still
  // re-resolves on `PATH` change.
  const onlyLinuxShimDir = join(scratch, "only-linux-cargo");
  mkdirSync(onlyLinuxShimDir, { recursive: true });
  const onlyLinuxCargo = join(onlyLinuxShimDir, "cargo");
  writeFileSync(onlyLinuxCargo, "#!/bin/sh\nexit 0\n");
  chmodSync(onlyLinuxCargo, 0o755);

  const pathOnlyWinToolsPlan = windowsFixtureBudgetPlan({
    root: virtualMountedDeep,
    stages: [{
      name: "focused",
      command: "env",
      args: [`PATH=${autoShimDir}`, "/bin/sh", "scripts/test-rust.sh"],
    }],
  }, "linux");
  const pinnedLinuxPathOverrideTemp = prepareLauncherTestTemp({
    root: virtualMountedDeep,
    repositoryRoots: pathOnlyWinToolsPlan.repositoryRoots,
    wrapperInteropRoots: pathOnlyWinToolsPlan.wrapperInteropRoots,
    env: { WSL_INTEROP: "1", PATH: onlyLinuxShimDir, TERMAL_TEST_USER_TEMP: join(scratch, "u-pin-linux-pin") },
    platform: "linux",
    enforceWindowsFixtureBudget: pathOnlyWinToolsPlan.mode,
    resolvedCargo: onlyLinuxCargo,
    translateWslPath: aliasTranslateWslPath,
    fsOps: aliasFsOps,
  });
  cleanupLauncherTestTemp(pinnedLinuxPathOverrideTemp, { removeRunRoot: true });

  const pathOnlyLinuxToolsPlan = windowsFixtureBudgetPlan({
    root: virtualMountedDeep,
    stages: [{
      name: "focused",
      command: "env",
      args: [`PATH=${onlyLinuxShimDir}`, "/bin/sh", "scripts/test-rust.sh"],
    }],
  }, "linux");
  assert.throws(
    () => prepareLauncherTestTemp({
      root: virtualMountedDeep,
      repositoryRoots: pathOnlyLinuxToolsPlan.repositoryRoots,
      wrapperInteropRoots: pathOnlyLinuxToolsPlan.wrapperInteropRoots,
      env: { WSL_INTEROP: "1", PATH: autoShimDir, TERMAL_TEST_USER_TEMP: join(scratch, "u-pin-win-pin") },
      platform: "linux",
      enforceWindowsFixtureBudget: pathOnlyLinuxToolsPlan.mode,
      resolvedCargo: join(autoShimDir, "cargo.exe"),
      translateWslPath: aliasTranslateWslPath,
      fsOps: aliasFsOps,
    }),
    /Windows Rust fixture directory budget exceeded for repository-local fixtures \(68 bytes > 67 bytes/u,
    "PATH-only override must not drop an absolute Windows cargo.exe pin",
  );

  for (const [label, stageArgs] of [
    ["clear env with WSL_INTEROP and cargo.exe PATH", ["-i", "WSL_INTEROP=1", `PATH=${autoShimDir}`, "/bin/sh", "scripts/test-rust.sh"]],
    ["unset TERMAL_TEST_CARGO falls back to /mnt auto-detection", ["-u", "TERMAL_TEST_CARGO", `PATH=${autoShimDir}`, "/bin/sh", "scripts/test-rust.sh"]],
    ["explicit TERMAL_TEST_CARGO=cargo.exe replaces Linux pin", ["TERMAL_TEST_CARGO=cargo.exe", `PATH=${autoShimDir}`, "/bin/sh", "scripts/test-rust.sh"]],
  ]) {
    const overridePlan = windowsFixtureBudgetPlan({
      root: virtualMountedDeep,
      stages: [{ name: "focused", command: "env", args: stageArgs }],
    }, "linux");
    assert.throws(
      () => prepareLauncherTestTemp({
        root: virtualMountedDeep,
        repositoryRoots: overridePlan.repositoryRoots,
        wrapperInteropRoots: overridePlan.wrapperInteropRoots,
        env: { WSL_INTEROP: "1", PATH: onlyLinuxShimDir, TERMAL_TEST_USER_TEMP: join(scratch, `u-pin-${label.replace(/[^a-z0-9]/giu, "")}`) },
        platform: "linux",
        enforceWindowsFixtureBudget: overridePlan.mode,
        resolvedCargo: onlyLinuxCargo,
        translateWslPath: aliasTranslateWslPath,
        fsOps: aliasFsOps,
      }),
      /Windows Rust fixture directory budget exceeded for repository-local fixtures \(68 bytes > 67 bytes/u,
      label,
    );
  }

  // `WSL_INTEROP` stays an independent condition and setting it does not drop
  // an absolute Linux pin, while a PATH-dependent bare `resolvedCargo` still
  // re-resolves when `PATH` changes.
  const wslInteropSetPlan = windowsFixtureBudgetPlan({
    root: virtualMountedDeep,
    stages: [{ name: "focused", command: "env", args: ["WSL_INTEROP=1", "/bin/sh", "scripts/test-rust.sh"] }],
  }, "linux");
  const wslInteropSetTemp = prepareLauncherTestTemp({
    root: virtualMountedDeep,
    repositoryRoots: wslInteropSetPlan.repositoryRoots,
    wrapperInteropRoots: wslInteropSetPlan.wrapperInteropRoots,
    env: { WSL_INTEROP: "1", PATH: autoShimDir, TERMAL_TEST_USER_TEMP: join(scratch, "u-pin-interop-pin") },
    platform: "linux",
    enforceWindowsFixtureBudget: wslInteropSetPlan.mode,
    resolvedCargo: onlyLinuxCargo,
    translateWslPath: aliasTranslateWslPath,
    fsOps: aliasFsOps,
  });
  cleanupLauncherTestTemp(wslInteropSetTemp, { removeRunRoot: true });

  const bareResolvedPathDropTemp = prepareLauncherTestTemp({
    root: virtualMountedDeep,
    repositoryRoots: pathOnlyLinuxToolsPlan.repositoryRoots,
    wrapperInteropRoots: pathOnlyLinuxToolsPlan.wrapperInteropRoots,
    env: { WSL_INTEROP: "1", PATH: autoShimDir, TERMAL_TEST_USER_TEMP: join(scratch, "u-pin-bare-drop") },
    platform: "linux",
    enforceWindowsFixtureBudget: pathOnlyLinuxToolsPlan.mode,
    resolvedCargo: "cargo.exe",
    translateWslPath: aliasTranslateWslPath,
    fsOps: aliasFsOps,
  });
  cleanupLauncherTestTemp(bareResolvedPathDropTemp, { removeRunRoot: true });

  // Failed `needsCargo` lookup sentinel (`resolvedCargo: ""`) must be preserved
  // across `PATH`-only stage overrides (set or unset `PATH`) so missing launcher
  // Cargo is never masked by a Windows checkout budget refusal on `/mnt/...`.
  for (const [label, stageArgs] of [
    ["PATH override with cargo.exe", [`PATH=${autoShimDir}`, "/bin/sh", "scripts/test-rust.sh"]],
    ["unset PATH", ["-u", "PATH", "/bin/sh", "scripts/test-rust.sh"]],
  ]) {
    const failedLookupPlan = windowsFixtureBudgetPlan({
      root: virtualMountedDeep,
      stages: [{ name: "focused", command: "env", args: stageArgs }],
    }, "linux");
    const failedLookupTemp = prepareLauncherTestTemp({
      root: virtualMountedDeep,
      repositoryRoots: failedLookupPlan.repositoryRoots,
      wrapperInteropRoots: failedLookupPlan.wrapperInteropRoots,
      env: { WSL_INTEROP: "1", PATH: autoShimDir, TERMAL_TEST_USER_TEMP: join(scratch, `u-pin-empty-${label.replace(/[^a-z0-9]/giu, "")}`) },
      platform: "linux",
      enforceWindowsFixtureBudget: failedLookupPlan.mode,
      resolvedCargo: "",
      translateWslPath: aliasTranslateWslPath,
      fsOps: aliasFsOps,
    });
    cleanupLauncherTestTemp(failedLookupTemp, { removeRunRoot: true });
  }

  // Relative wrapper scripts without `env -C` still resolve against the
  // physical stage working directory (matching `env -u PWD /bin/sh ../scripts/test-rust.sh`).
  const aliasInDeepToShort = join(deepCheckout, "link-short");
  symlinkSync(shortSub, aliasInDeepToShort, "dir");
  const aliasPassPlan = windowsFixtureBudgetPlan({
    root: deepCheckout,
    stages: [{
      name: "focused",
      cwd: "link-short",
      command: "env",
      args: ["-u", "PWD", "/bin/sh", "../scripts/test-rust.sh"],
    }],
  }, "linux");
  const aliasPassTemp = prepareLauncherTestTemp({
    root: deepCheckout,
    repositoryRoots: aliasPassPlan.repositoryRoots,
    wrapperInteropRoots: aliasPassPlan.wrapperInteropRoots,
    env: { ...baseEnv, PATH: autoShimDir, TERMAL_TEST_USER_TEMP: join(scratch, "u-rel-alias-pass") },
    platform: "linux",
    enforceWindowsFixtureBudget: aliasPassPlan.mode,
    translateWslPath,
  });
  cleanupLauncherTestTemp(aliasPassTemp, { removeRunRoot: true });

  const aliasOverPlan = windowsFixtureBudgetPlan({
    root: shortCheckout,
    stages: [{
      name: "focused",
      cwd: "link-deep",
      command: "env",
      args: ["-u", "PWD", "/bin/sh", "../scripts/test-rust.sh"],
    }],
  }, "linux");
  assert.throws(
    () => prepareLauncherTestTemp({
      root: shortCheckout,
      repositoryRoots: aliasOverPlan.repositoryRoots,
      wrapperInteropRoots: aliasOverPlan.wrapperInteropRoots,
      env: { ...baseEnv, PATH: autoShimDir, TERMAL_TEST_USER_TEMP: join(scratch, "u-rel-alias-over") },
      platform: "linux",
      enforceWindowsFixtureBudget: aliasOverPlan.mode,
      translateWslPath,
    }),
    /Windows Rust fixture directory budget exceeded for repository-local fixtures \(68 bytes > 67 bytes/u,
    "relative wrapper script without env -C from symlinked cwd pointing into 68-byte checkout must refuse",
  );

  // When effective stage PWD is a valid logical alias for the physical cwd
  // (without `.` or `..`), POSIX shells retain logical PWD for `cd "$(dirname "$0")/.."`:
  // - `PWD=<67B>/link-deep` (symlink to 68B/sub) returns logically to 67B -> passes.
  // - `PWD=<68B>/link-short` (symlink to 67B/sub) returns logically to 68B -> refuses.
  // - Foreign/unmatched PWD falls back to physical cwd (`68B/link-short` -> 67B passes;
  //   `67B/link-deep` -> 68B refuses).
  const aliasLogicalShortLinkToDeep = join(shortCheckout, "link-deep");
  const logicalPwdCases = [
    {
      label: "matching logical PWD on 67B alias to 68B/sub passes",
      root: shortCheckout,
      cwd: "link-deep",
      pwd: aliasLogicalShortLinkToDeep,
      tempName: "u-pwd-logical-pass",
      expectPass: true,
    },
    {
      label: "matching logical PWD on 68B alias to 67B/sub refuses 68B checkout",
      root: deepCheckout,
      cwd: "link-short",
      pwd: aliasInDeepToShort,
      tempName: "u-pwd-logical-over",
      expectedError: /Windows Rust fixture directory budget exceeded for repository-local fixtures \(68 bytes > 67 bytes/u,
    },
    {
      label: "foreign PWD on 68B alias to 67B/sub falls back to physical 67B checkout",
      root: deepCheckout,
      cwd: "link-short",
      pwd: deepCheckout,
      tempName: "u-pwd-foreign-pass",
      expectPass: true,
    },
    {
      label: "foreign PWD on 67B alias to 68B/sub falls back to physical 68B checkout",
      root: shortCheckout,
      cwd: "link-deep",
      pwd: shortCheckout,
      tempName: "u-pwd-foreign-over",
      expectedError: /Windows Rust fixture directory budget exceeded for repository-local fixtures \(68 bytes > 67 bytes/u,
    },
  ];
  for (const testCase of logicalPwdCases) {
    const plan = windowsFixtureBudgetPlan({
      root: testCase.root,
      stages: [{
        name: "focused",
        cwd: testCase.cwd,
        command: "bash",
        args: ["../scripts/test-rust.sh"],
      }],
    }, "linux");
    const callPrepare = () => prepareLauncherTestTemp({
      root: testCase.root,
      repositoryRoots: plan.repositoryRoots,
      wrapperInteropRoots: plan.wrapperInteropRoots,
      env: { ...baseEnv, PATH: autoShimDir, PWD: testCase.pwd, TERMAL_TEST_USER_TEMP: join(scratch, testCase.tempName) },
      platform: "linux",
      enforceWindowsFixtureBudget: plan.mode,
      translateWslPath,
    });
    if (testCase.expectPass) {
      const prepared = callPrepare();
      cleanupLauncherTestTemp(prepared, { removeRunRoot: true });
    } else {
      assert.throws(callPrepare, testCase.expectedError, testCase.label);
    }
  }

  // Shell `-o physical` (and combined `-*o physical`, e.g. `-eo physical`)
  // falls back conservatively without assigning a bogus logical checkout root
  // or inferring Windows Cargo from a mounted caller, while `+o physical`,
  // `-n`, `-c` data, and non-wrapper script operands keep their contracts.
  for (const [label, rootDir, cwdDir, pwdDir, shellArgs] of [
    ["-o physical on 68B alias to 67B/sub avoids false logical refusal", deepCheckout, "link-short", aliasInDeepToShort, ["-o", "physical", "../scripts/test-rust.sh"]],
    ["-eo physical on 68B alias to 67B/sub avoids false logical refusal", deepCheckout, "link-short", aliasInDeepToShort, ["-eo", "physical", "../scripts/test-rust.sh"]],
    ["-o physical on 67B alias to 68B/sub assigns no false 67B checkout root", shortCheckout, "link-deep", aliasLogicalShortLinkToDeep, ["-o", "physical", "../scripts/test-rust.sh"]],
  ]) {
    const physicalPlan = windowsFixtureBudgetPlan({
      root: rootDir,
      stages: [{ name: "focused", cwd: cwdDir, command: "bash", args: shellArgs }],
    }, "linux");
    assert.equal(physicalPlan.mode, "wrapper", label);
    assert.deepEqual(physicalPlan.repositoryRoots, [], label);
    assert.equal(physicalPlan.wrapperInteropRoots.length, 1, label);
    assert.equal(physicalPlan.wrapperInteropRoots[0].barePathLookup, true, label);
    const prepared = prepareLauncherTestTemp({
      root: rootDir,
      repositoryRoots: physicalPlan.repositoryRoots,
      wrapperInteropRoots: physicalPlan.wrapperInteropRoots,
      env: { ...baseEnv, PATH: autoShimDir, PWD: pwdDir, TERMAL_TEST_USER_TEMP: join(scratch, `u-phys-${label.replace(/[^a-z0-9]/giu, "").slice(0, 12)}`) },
      platform: "linux",
      enforceWindowsFixtureBudget: physicalPlan.mode,
      translateWslPath,
    });
    cleanupLauncherTestTemp(prepared, { removeRunRoot: true });
  }
  for (const [label, shellArgs] of [
    ["+o physical alone keeps logical wrapper preflight recognition", ["+o", "physical", "../scripts/test-rust.sh"]],
    ["-o physical +P clears physical and restores logical wrapper preflight", ["-o", "physical", "+P", "../scripts/test-rust.sh"]],
    ["-P +o physical clears physical and restores logical wrapper preflight", ["-P", "+o", "physical", "../scripts/test-rust.sh"]],
  ]) {
    const clearedPhysicalPlan = windowsFixtureBudgetPlan({
      root: deepCheckout,
      stages: [{ name: "focused", cwd: "link-short", command: "bash", args: shellArgs }],
    }, "linux");
    assert.throws(
      () => prepareLauncherTestTemp({
        root: deepCheckout,
        repositoryRoots: clearedPhysicalPlan.repositoryRoots,
        wrapperInteropRoots: clearedPhysicalPlan.wrapperInteropRoots,
        env: { ...baseEnv, PATH: autoShimDir, PWD: aliasInDeepToShort, TERMAL_TEST_USER_TEMP: join(scratch, `u-clr-phys-${label.replace(/[^a-z0-9]/giu, "").slice(0, 12)}`) },
        platform: "linux",
        enforceWindowsFixtureBudget: clearedPhysicalPlan.mode,
        translateWslPath,
      }),
      /Windows Rust fixture directory budget exceeded for repository-local fixtures \(68 bytes > 67 bytes/u,
      label,
    );
  }
  const nestedPhysicalWrapperPlan = windowsFixtureBudgetPlan({
    root: deepCheckout,
    stages: [{ name: "focused", cwd: "link-short", command: "bash", args: ["-o", "physical", "-c", "sh -c 'exec ../scripts/test-rust.sh'"] }],
  }, "linux");
  assert.equal(nestedPhysicalWrapperPlan.mode, false, "outer -o physical prevents logical wrapper root inference through nested shell");
  assert.deepEqual(nestedPhysicalWrapperPlan.repositoryRoots, []);
  const shortFlagPhysicalWrapperPlan = windowsFixtureBudgetPlan({
    root: shortCheckout,
    stages: [{ name: "focused", cwd: "link-deep", command: "bash", args: ["-P", "../scripts/test-rust.sh"] }],
  }, "linux");
  assert.equal(shortFlagPhysicalWrapperPlan.mode, "wrapper");
  assert.deepEqual(shortFlagPhysicalWrapperPlan.repositoryRoots, []);
  for (const [label, shellArgs] of [
    ["-o physical -n remains syntax-only", ["-o", "physical", "-n", "../scripts/test-rust.sh"]],
    ["-o physical -c ignores data mentioning test-rust.sh", ["-o", "physical", "-c", "echo scripts/test-rust.sh"]],
    ["-co physical keeps conservative undetermined target", ["-co", "physical", "exec ../scripts/test-rust.sh"]],
    ["-co noexec remains syntax-only", ["-co", "noexec", "exec ../scripts/test-rust.sh"]],
    ["-co with missing command text does not mistake -o operand for command", ["-co", "scripts/test-rust.sh"]],
    ["-co pipefail with missing command text stays ignored", ["-co", "pipefail"]],
  ]) {
    const ignoredPhysical = windowsFixtureBudgetPlan({
      root: deepCheckout,
      stages: [{ name: "focused", cwd: "link-short", command: "bash", args: shellArgs }],
    }, "linux");
    assert.equal(ignoredPhysical.mode, false, label);
    assert.deepEqual(ignoredPhysical.repositoryRoots, [], label);
    assert.equal(ignoredPhysical.wrapperInteropRoots, undefined, label);
  }
  const physicalHelperFallback = windowsFixtureBudgetPlan({
    root: deepCheckout,
    stages: [{ name: "focused", cwd: "link-short", command: "bash", args: ["-o", "physical", "helper.sh", "../scripts/test-rust.sh"] }],
  }, "linux");
  assert.deepEqual(
    physicalHelperFallback,
    {
      mode: "wrapper",
      repositoryRoots: [],
      wrapperInteropRoots: [{ windowsPath: false, path: deepCheckout, barePathLookup: true }],
    },
    "-o physical helper.sh preserves temp-only wrapper fallback without inferring checkout root",
  );
  const combinedCoPhysicalShort = windowsFixtureBudgetPlan({
    root: shortCheckout,
    stages: [{ name: "focused", cwd: "link-deep", command: "bash", args: ["-co", "physical", "exec ../scripts/test-rust.sh"] }],
  }, "linux");
  assert.equal(combinedCoPhysicalShort.mode, false, "-co physical on 67B alias to 68B/sub assigns no false 67B checkout root");
  assert.deepEqual(combinedCoPhysicalShort.repositoryRoots, []);
  for (const [label, shellArgs] of [
    ["plain -c keeps wrapper command recognition", ["-c", "exec ../scripts/test-rust.sh"]],
    ["combined -co pipefail recognizes command text after option operand", ["-co", "pipefail", "exec ../scripts/test-rust.sh"]],
  ]) {
    const commandPlan = windowsFixtureBudgetPlan({
      root: deepCheckout,
      stages: [{ name: "focused", cwd: "link-short", command: "bash", args: shellArgs }],
    }, "linux");
    assert.equal(commandPlan.mode, "wrapper", label);
    assert.equal(commandPlan.repositoryRoots.length, 1, label);
    assert.throws(
      () => prepareLauncherTestTemp({
        root: deepCheckout,
        repositoryRoots: commandPlan.repositoryRoots,
        wrapperInteropRoots: commandPlan.wrapperInteropRoots,
        env: { ...baseEnv, PATH: autoShimDir, PWD: aliasInDeepToShort, TERMAL_TEST_USER_TEMP: join(scratch, `u-co-${label.length}`) },
        platform: "linux",
        enforceWindowsFixtureBudget: commandPlan.mode,
        translateWslPath,
      }),
      /Windows Rust fixture directory budget exceeded for repository-local fixtures \(68 bytes > 67 bytes/u,
      label,
    );
  }
});

test("prepareLauncherTestTemp enforces Win32 MSYS env -C targets and refuses unresolved or missing directories", (t) => {
  const scratch = sandbox(t);
  const exactDir = join(scratch, "exact");
  const overDir = join(scratch, "over");
  mkdirSync(exactDir, { recursive: true });
  mkdirSync(overDir, { recursive: true });
  writeFileSync(join(exactDir, "Cargo.toml"), "[package]\nname = \"exact\"\nversion = \"0.1.0\"\n");
  writeFileSync(join(overDir, "Cargo.toml"), "[package]\nname = \"over\"\nversion = \"0.1.0\"\n");
  const exactWinRoot = `C:\\${"e".repeat(WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("C:\\\\.tmp", "utf8"))}`;
  const overWinRoot = `C:\\${"o".repeat(WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("C:\\\\.tmp", "utf8") + 1)}`;
  const overMsysPath = `/c/${"o".repeat(WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("C:\\\\.tmp", "utf8") + 1)}`;
  const exactMsysPath = `/c/${"e".repeat(WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("C:\\\\.tmp", "utf8"))}`;
  const dExactWinRoot = `D:\\${"e".repeat(WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("D:\\\\.tmp", "utf8"))}`;
  const dOverWinRoot = `D:\\${"o".repeat(WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("D:\\\\.tmp", "utf8") + 1)}`;
  const dExactMsysPath = `/d/${"e".repeat(WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("D:\\\\.tmp", "utf8"))}`;
  const dOverMsysPath = `/d/${"o".repeat(WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("D:\\\\.tmp", "utf8") + 1)}`;
  const userTemp = join(scratch, "u");
  mkdirSync(userTemp, { recursive: true });
  const overUserTemp = join(scratch, "o");
  mkdirSync(overUserTemp, { recursive: true });
  const borderlineUserTemp = join(scratch, "b");
  mkdirSync(borderlineUserTemp, { recursive: true });
  const exactRunUserTemp = join(scratch, "e");
  mkdirSync(exactRunUserTemp, { recursive: true });
  const nestedExactUserTemp = join(scratch, "n");
  mkdirSync(nestedExactUserTemp, { recursive: true });
  const nestedOverUserTemp = join(scratch, "m");
  mkdirSync(nestedOverUserTemp, { recursive: true });
  const userTempTestsRoot = join(userTemp, "termal", "tests");
  const canonicalUserTempTestsRoot = join(fs.realpathSync.native(userTemp), "termal", "tests");
  const overUserTempTestsRoot = join(overUserTemp, "termal", "tests");
  const canonicalOverUserTempTestsRoot = join(fs.realpathSync.native(overUserTemp), "termal", "tests");
  const borderlineTestsRoot = join(borderlineUserTemp, "termal", "tests");
  const canonicalBorderlineTestsRoot = join(fs.realpathSync.native(borderlineUserTemp), "termal", "tests");
  const exactRunTestsRoot = join(exactRunUserTemp, "termal", "tests");
  const canonicalExactRunTestsRoot = join(fs.realpathSync.native(exactRunUserTemp), "termal", "tests");
  const nestedExactTestsRoot = join(nestedExactUserTemp, "termal", "tests");
  const canonicalNestedExactTestsRoot = join(fs.realpathSync.native(nestedExactUserTemp), "termal", "tests");
  const nestedOverTestsRoot = join(nestedOverUserTemp, "termal", "tests");
  const canonicalNestedOverTestsRoot = join(fs.realpathSync.native(nestedOverUserTemp), "termal", "tests");
  const overWinUserTempRoot = `C:\\${"u".repeat(48)}`;
  const overWinUserTempTestsRoot = `${overWinUserTempRoot}\\termal\\tests`;
  // 67 bytes exact (`C:\` + 51 + `\termal\tests`) and 68 bytes without `run-XXXXXX`.
  const exactProductWinTempRoot = `C:\\${"p".repeat(51)}`;
  const overProductWinTempRoot = `C:\\${"q".repeat(52)}`;
  const overProductWinTestsRoot = `${overProductWinTempRoot}\\termal\\tests`;
  // 57 bytes: `run-XXXXXX` is 68 bytes (> 67), explicit `run-1` is 63 bytes (<= 67).
  const borderlineWinTestsRoot = `C:\\${"b".repeat(41)}\\termal\\tests`;
  // 56 bytes: `run-XXXXXX` is 67 bytes (valid direct run), nested `\termal\tests` is 80 bytes (> 67).
  const exactRunWinTestsRoot = `C:\\${"e".repeat(40)}\\termal\\tests`;
  // 43 bytes: `run-XXXXXX` is 54 bytes, nested `\termal\tests` is 67 bytes exact (<= 67).
  const nestedExactWinTestsRoot = `C:\\${"n".repeat(27)}\\termal\\tests`;
  // 44 bytes: `run-XXXXXX` is 55 bytes, nested `\termal\tests` is 68 bytes (> 67).
  const nestedOverWinTestsRoot = `C:\\${"m".repeat(28)}\\termal\\tests`;
  // Qualified UNC roots (using injected fsOps only; zero network I/O on WinB):
  // Direct suffix `\termal\tests` = 13 B -> 54 B (67 B exact) and 55 B (68 B over).
  const uncExactDirectWinRoot = `\\\\srv\\sh\\${"d".repeat(45)}`;
  const uncOverDirectWinRoot = `\\\\srv\\sh\\${"d".repeat(46)}`;
  const uncExactDirectFwd = `//srv/sh/${"d".repeat(45)}`;
  const uncOverDirectFwd = `//srv/sh/${"d".repeat(46)}`;
  // Wrapper suffix `\termal\tests\run-XXXXXX` = 24 B -> 43 B (67 B exact) and 44 B (68 B over).
  const uncExactWrapperWinRoot = `\\\\srv\\sh\\${"w".repeat(34)}`;
  const uncOverWrapperWinRoot = `\\\\srv\\sh\\${"w".repeat(35)}`;
  const uncExactWrapperFwd = `//srv/sh/${"w".repeat(34)}`;
  const uncOverWrapperFwd = `//srv/sh/${"w".repeat(35)}`;
  const uncShortWinRoot = "\\\\srv\\sh\\t";
  const uncShortFwd = "//srv/sh/t";
  const exactNestedWinDir = `${exactWinRoot}\\nested`;
  const overNestedWinDir = `${overWinRoot}\\nested`;
  const overUiJunctionToExact = `${overWinRoot}\\ui-junc`;
  const exactUiJunctionToOver = `${exactWinRoot}\\ui-junc`;
  const overPkgJunctionToExact = `${overWinRoot}\\pkg-junc`;
  const exactPkgJunctionToOver = `${exactWinRoot}\\pkg-junc`;
  const realLocalRoots = [scratch, fs.realpathSync.native(scratch)];
  const registerRealLocalRoot = (dir) => {
    if (!dir) return;
    realLocalRoots.push(dir);
    try {
      realLocalRoots.push(fs.realpathSync.native(dir));
    } catch {
      // Directory may not exist yet.
    }
  };
  const isRealLocalPath = (p) => {
    if (typeof p !== "string") return false;
    const norm = (value) => {
      const unified = value.replaceAll("/", "\\");
      return process.platform === "win32" ? unified.toLowerCase() : unified;
    };
    const normalizedPath = norm(p);
    return realLocalRoots.some((base) => {
      const normalizedBase = norm(base);
      return normalizedPath === normalizedBase || normalizedPath.startsWith(`${normalizedBase}\\`);
    });
  };
  const mockEnoent = (p) => Object.assign(new Error(`ENOENT: ${p}`), { code: "ENOENT" });
  const observedSimulatedProbes = [];
  const recordSimulatedProbe = (op, p) => {
    if (typeof p === "string" && !isRealLocalPath(p)) {
      observedSimulatedProbes.push({ op, path: p });
    }
  };
  const winFsOps = {
    lstatSync: (p, opts) => {
      recordSimulatedProbe("lstatSync", p);
      if (
        p === uncExactDirectWinRoot ||
        p === uncOverDirectWinRoot ||
        p === uncExactWrapperWinRoot ||
        p === uncOverWrapperWinRoot ||
        p === uncShortWinRoot
      ) {
        return fs.lstatSync(exactDir, opts);
      }
      if (
        p === exactWinRoot ||
        p === exactNestedWinDir ||
        p === exactUiJunctionToOver ||
        p === exactPkgJunctionToOver ||
        p === dExactWinRoot ||
        p === "C:\\c\\project" ||
        p === "C:\\c\\alias" ||
        p === "C:\\tmp\\exact-checkout" ||
        p === "D:\\c\\sub" ||
        p === "C:\\t" ||
        p === "c:\\t" ||
        p === overWinUserTempRoot ||
        p === exactProductWinTempRoot ||
        p === overProductWinTempRoot
      ) {
        return fs.lstatSync(exactDir, opts);
      }
      if (
        p === overWinRoot ||
        p === overNestedWinDir ||
        p === overUiJunctionToExact ||
        p === overPkgJunctionToExact ||
        p === dOverWinRoot ||
        p === "C:\\alias" ||
        p === "C:\\tmp\\over-checkout"
      ) {
        return fs.lstatSync(overDir, opts);
      }
      if (
        p === `${exactWinRoot}\\Cargo.toml` ||
        p === `${dExactWinRoot}\\Cargo.toml` ||
        p === "C:\\c\\project\\Cargo.toml" ||
        p === "C:\\c\\alias\\Cargo.toml" ||
        p === "C:\\tmp\\exact-checkout\\Cargo.toml" ||
        p === "D:\\c\\sub\\Cargo.toml"
      ) {
        return fs.lstatSync(join(exactDir, "Cargo.toml"), opts);
      }
      if (
        p === `${overWinRoot}\\Cargo.toml` ||
        p === `${dOverWinRoot}\\Cargo.toml` ||
        p === "C:\\alias\\Cargo.toml" ||
        p === "C:\\tmp\\over-checkout\\Cargo.toml"
      ) {
        return fs.lstatSync(join(overDir, "Cargo.toml"), opts);
      }
      if (
        p === `${exactWinRoot}\\.tmp` ||
        p === `${exactNestedWinDir}\\.tmp` ||
        p === `${overWinRoot}\\.tmp` ||
        p === `${overNestedWinDir}\\.tmp` ||
        p === `${dExactWinRoot}\\.tmp` ||
        p === `${dOverWinRoot}\\.tmp` ||
        p === "C:\\c\\project\\.tmp" ||
        p === "C:\\c\\alias\\.tmp" ||
        p === "C:\\alias\\.tmp" ||
        p === "C:\\tmp\\exact-checkout\\.tmp" ||
        p === "C:\\tmp\\over-checkout\\.tmp" ||
        p === "D:\\c\\sub\\.tmp" ||
        p === "C:\\missing" ||
        p.startsWith("C:\\d\\") ||
        p.startsWith("C:\\t\\") ||
        p.startsWith("c:\\t\\") ||
        p.startsWith(`${overWinUserTempRoot}\\`) ||
        p.startsWith(`${exactProductWinTempRoot}\\`) ||
        p.startsWith(`${overProductWinTempRoot}\\`) ||
        p.startsWith(`${uncExactDirectWinRoot}\\`) ||
        p.startsWith(`${uncOverDirectWinRoot}\\`) ||
        p.startsWith(`${uncExactWrapperWinRoot}\\`) ||
        p.startsWith(`${uncOverWrapperWinRoot}\\`) ||
        p.startsWith(`${uncShortWinRoot}\\`)
      ) {
        throw mockEnoent(p);
      }
      if (!isRealLocalPath(p)) {
        throw mockEnoent(p);
      }
      return fs.lstatSync(p, opts);
    },
    realpathSyncNative: (p) => {
      recordSimulatedProbe("realpathSyncNative", p);
      if (p === uncExactDirectWinRoot) return `\\\\?\\UNC\\${uncExactDirectWinRoot.slice(2)}`;
      if (p === uncOverDirectWinRoot) return `\\\\?\\UNC\\${uncOverDirectWinRoot.slice(2)}`;
      if (p === uncExactWrapperWinRoot) return `\\\\?\\UNC\\${uncExactWrapperWinRoot.slice(2)}`;
      if (p === uncOverWrapperWinRoot) return `\\\\?\\UNC\\${uncOverWrapperWinRoot.slice(2)}`;
      if (p === uncShortWinRoot) return `\\\\?\\UNC\\${uncShortWinRoot.slice(2)}`;
      if (p === exactWinRoot || p === "C:\\c\\alias" || p === "C:\\tmp\\exact-checkout" || p === overPkgJunctionToExact) return exactWinRoot;
      if (p === exactNestedWinDir || p === overUiJunctionToExact) return exactNestedWinDir;
      if (p === overWinRoot || p === "C:\\alias" || p === "C:\\tmp\\over-checkout" || p === exactPkgJunctionToOver) return overWinRoot;
      if (p === overNestedWinDir || p === exactUiJunctionToOver) return overNestedWinDir;
      if (p === dExactWinRoot || p === "D:\\c\\sub") return dExactWinRoot;
      if (p === dOverWinRoot) return dOverWinRoot;
      if (p === "C:\\c\\project") return "C:\\c\\project";
      if (p === "C:\\t" || p === "c:\\t") return "C:\\t";
      const normalizeWinDrivePrefix = (value) => (
        typeof value === "string" && /^[a-z]:[\\/]/u.test(value)
          ? `${value[0].toUpperCase()}${value.slice(1)}`
          : value
      );
      const matchesWinDrivePath = (candidate, target) => (
        candidate === target ||
        (process.platform === "win32" && normalizeWinDrivePrefix(candidate) === normalizeWinDrivePrefix(target))
      );
      if (p === overWinUserTempRoot || normalizeWinDrivePrefix(p) === overWinUserTempRoot) return overWinUserTempRoot;
      if (p === exactProductWinTempRoot) return exactProductWinTempRoot;
      if (p === overProductWinTempRoot) return overProductWinTempRoot;
      if (matchesWinDrivePath(p, userTempTestsRoot) || matchesWinDrivePath(p, canonicalUserTempTestsRoot)) return "C:\\u\\termal\\tests";
      if (matchesWinDrivePath(p, overUserTempTestsRoot) || matchesWinDrivePath(p, canonicalOverUserTempTestsRoot)) return overWinUserTempTestsRoot;
      if (p === borderlineTestsRoot || p === canonicalBorderlineTestsRoot) return borderlineWinTestsRoot;
      if (p === exactRunTestsRoot || p === canonicalExactRunTestsRoot) return exactRunWinTestsRoot;
      if (p === nestedExactTestsRoot || p === canonicalNestedExactTestsRoot) return nestedExactWinTestsRoot;
      if (p === nestedOverTestsRoot || p === canonicalNestedOverTestsRoot) return nestedOverWinTestsRoot;
      if (!isRealLocalPath(p)) {
        throw mockEnoent(p);
      }
      return fs.realpathSync.native(p);
    },
    statSync: (p, opts) => {
      recordSimulatedProbe("statSync", p);
      if (
        p === exactWinRoot ||
        p === exactNestedWinDir ||
        p === exactUiJunctionToOver ||
        p === exactPkgJunctionToOver ||
        p === dExactWinRoot ||
        p === "C:\\c\\project" ||
        p === "C:\\c\\alias" ||
        p === "C:\\tmp\\exact-checkout" ||
        p === "D:\\c\\sub" ||
        p === "C:\\t" ||
        p === "c:\\t" ||
        p === overWinUserTempRoot ||
        p === exactProductWinTempRoot ||
        p === overProductWinTempRoot ||
        p === uncExactDirectWinRoot ||
        p === uncOverDirectWinRoot ||
        p === uncExactWrapperWinRoot ||
        p === uncOverWrapperWinRoot ||
        p === uncShortWinRoot
      ) {
        return fs.statSync(exactDir, opts);
      }
      if (
        p === overWinRoot ||
        p === overNestedWinDir ||
        p === overUiJunctionToExact ||
        p === overPkgJunctionToExact ||
        p === dOverWinRoot ||
        p === "C:\\alias" ||
        p === "C:\\tmp\\over-checkout"
      ) {
        return fs.statSync(overDir, opts);
      }
      if (
        p === `${exactWinRoot}\\Cargo.toml` ||
        p === `${exactWinRoot}/Cargo.toml` ||
        p === `${overPkgJunctionToExact}\\Cargo.toml` ||
        p === `${overPkgJunctionToExact}/Cargo.toml` ||
        p === `${dExactWinRoot}\\Cargo.toml` ||
        p === "C:\\c\\project\\Cargo.toml" ||
        p === "C:\\c\\alias\\Cargo.toml" ||
        p === "C:\\tmp\\exact-checkout\\Cargo.toml" ||
        p === "D:\\c\\sub\\Cargo.toml"
      ) {
        return fs.statSync(join(exactDir, "Cargo.toml"), opts);
      }
      if (
        p === `${overWinRoot}\\Cargo.toml` ||
        p === `${overWinRoot}/Cargo.toml` ||
        p === `${exactPkgJunctionToOver}\\Cargo.toml` ||
        p === `${exactPkgJunctionToOver}/Cargo.toml` ||
        p === `${dOverWinRoot}\\Cargo.toml` ||
        p === "C:\\alias\\Cargo.toml" ||
        p === "C:\\tmp\\over-checkout\\Cargo.toml"
      ) {
        return fs.statSync(join(overDir, "Cargo.toml"), opts);
      }
      if (!isRealLocalPath(p)) {
        throw mockEnoent(p);
      }
      return fs.statSync(p, opts);
    },
  };

  // MSYS `/c/<over>` and native `C:\<over>` both refuse over-budget checkouts.
  for (const [label, chdirArg] of [
    ["MSYS /c/<over>", overMsysPath],
    ["native C:\\<over>", overWinRoot],
  ]) {
    const plan = windowsFixtureBudgetPlan({
      root: exactWinRoot,
      stages: [{ name: "focused", command: "env.exe", args: ["-C", chdirArg, "cargo.exe", "test"] }],
    }, "win32");
    assert.throws(
      () => prepareLauncherTestTemp({
        root: exactWinRoot,
        repositoryRoots: plan.repositoryRoots,
        env: { TERMAL_TEST_USER_TEMP: userTemp },
        platform: "win32",
        enforceWindowsFixtureBudget: plan.mode,
        fsOps: winFsOps,
      }),
      /Windows Rust fixture directory budget exceeded for repository-local fixtures \(68 bytes > 67 bytes/u,
      label,
    );
  }

  // Exact 67-byte MSYS `/c/<exact>` and native `C:\<exact>` targets pass the
  // repository-local budget check cleanly (full pass on Windows with a
  // budget-valid temp base; on Linux, reaches only the later user-temp check
  // rather than refusing the repository-local target).
  let winShortUserTemp;
  if (process.platform === "win32") {
    const shortParent = resolveSplitCleanupTestBase();
    if (shortParent.privateParent) {
      winShortUserTemp = mkdtempSync(join(shortParent.privateParent, "s"));
      t.after(() => rmSync(winShortUserTemp, { recursive: true, force: true }));
    } else {
      assert.ok(shortParent.sharedTempBase, "expected budget-valid sharedTempBase on Windows");
      winShortUserTemp = shortParent.sharedTempBase;
    }
    registerRealLocalRoot(winShortUserTemp);
  }
  for (const [label, chdirArg] of [
    ["MSYS /c/<exact>", exactMsysPath],
    ["native C:\\<exact>", exactWinRoot],
  ]) {
    const plan = windowsFixtureBudgetPlan({
      root: exactWinRoot,
      stages: [{ name: "focused", command: "env.exe", args: ["-C", chdirArg, "cargo.exe", "test"] }],
    }, "win32");
    assert.equal(plan.repositoryRoots.length, 1, label);
    assert.equal(plan.repositoryRoots[0].path, exactWinRoot, label);
    assert.equal(plan.repositoryRoots[0].fromEnvChdir, true, label);
    if (process.platform === "win32") {
      const prepared = prepareLauncherTestTemp({
        root: exactWinRoot,
        repositoryRoots: plan.repositoryRoots,
        env: { TERMAL_TEST_USER_TEMP: winShortUserTemp },
        platform: "win32",
        enforceWindowsFixtureBudget: plan.mode,
        fsOps: winFsOps,
      });
      cleanupLauncherTestTemp(prepared, { removeRunRoot: true });
    } else {
      let thrown;
      try {
        const prepared = prepareLauncherTestTemp({
          root: exactWinRoot,
          repositoryRoots: plan.repositoryRoots,
          env: { TERMAL_TEST_USER_TEMP: userTemp },
          platform: "win32",
          enforceWindowsFixtureBudget: plan.mode,
          fsOps: winFsOps,
        });
        cleanupLauncherTestTemp(prepared, { removeRunRoot: true });
      } catch (error) {
        thrown = error;
      }
      if (thrown) {
        assert.doesNotMatch(thrown.message, /repository-local fixtures|cannot resolve Windows checkout target/u, `${label}: ${thrown.message}`);
        assert.match(thrown.message, /Windows Rust fixture directory budget exceeded \(/u, `${label}: ${thrown.message}`);
      }
    }
  }

  // Native Win32 launcher preflight (`findManifestUpward`) walks upward from
  // the effective logical cwd passed to Cargo before canonicalizing the
  // selected package directory:
  // - no manifest in `ui`: logical 68 -> physical 67 refuses at 68 B; logical
  //   67 -> physical 68 passes at 67 B;
  // - manifest visible directly through the junction: the canonical package
  //   directory governs (68 B refuses, 67 B passes).
  const junctionTempEnv = {
    TERMAL_TEST_USER_TEMP: process.platform === "win32" ? winShortUserTemp : userTemp,
  };
  for (const [label, targetDir, expectRefuse] of [
    ["launcher preflight: logical 68-byte ui junction to 67-byte ui refuses at 68 B", overUiJunctionToExact, true],
    ["launcher preflight: logical 67-byte ui junction to 68-byte ui passes at 67 B", exactUiJunctionToOver, false],
    ["launcher preflight: manifest visible through junction to 67-byte package passes at 67 B", overPkgJunctionToExact, false],
    ["launcher preflight: manifest visible through junction to 68-byte package refuses at 68 B", exactPkgJunctionToOver, true],
  ]) {
    const plan = windowsFixtureBudgetPlan({
      root: exactWinRoot,
      stages: [{ name: "focused", command: "cargo.exe", args: ["+nightly", "-Z", "unstable-options", "-C", targetDir, "test"] }],
    }, "win32");
    assert.equal(plan.mode, "direct-win32", label);
    assert.equal(plan.repositoryRoots.length, 1, label);
    assert.equal(plan.repositoryRoots[0].path, targetDir, label);
    assert.equal(plan.repositoryRoots[0].findManifestUpward, true, label);
    if (expectRefuse) {
      assert.throws(
        () => prepareLauncherTestTemp({
          root: exactWinRoot,
          repositoryRoots: plan.repositoryRoots,
          env: junctionTempEnv,
          platform: "win32",
          enforceWindowsFixtureBudget: plan.mode,
          fsOps: winFsOps,
        }),
        (error) => {
          assert.match(error.message, /Windows Rust fixture directory budget exceeded for repository-local fixtures \(68 bytes > 67 bytes/u, `${label}: ${error.message}`);
          assert.ok(error.message.includes(`${overWinRoot}\\.tmp`), `${label}: ${error.message}`);
          assert.match(error.message, /shallower checkout/u, `${label}: ${error.message}`);
          return true;
        },
        label,
      );
    } else {
      const prepared = prepareLauncherTestTemp({
        root: exactWinRoot,
        repositoryRoots: plan.repositoryRoots,
        env: junctionTempEnv,
        platform: "win32",
        enforceWindowsFixtureBudget: plan.mode,
        fsOps: winFsOps,
      });
      cleanupLauncherTestTemp(prepared, { removeRunRoot: true });
    }
  }

  // Grouped Cargo global flags (`-qC <dir>`, `-qC<dir>`, `-vZ <flag>` + `-C`),
  // short manifest `-m`/`-qm` (all six forms, matching `--manifest-path`),
  // subcommand grouped help (`test -qh`), and global early-exit info queries
  // (`--help`, `-h`, `-qh`, `--version`, `-V`, `-qV`, `--list`, `--explain`,
  // first `-Z help` only) in launcher planning + preflight.
  for (const [label, stageRoot, cargoArgs, expectedTarget, expectRefuse] of [
    ["launcher preflight: grouped -qC over budget refuses at 68 B", exactWinRoot, ["+nightly", "-Z", "unstable-options", "-qC", overWinRoot, "test", "--bin", "termal"], overWinRoot, true],
    ["launcher preflight: attached -qC<dir> over budget refuses at 68 B", exactWinRoot, ["+nightly", "-Z", "unstable-options", `-qC${overWinRoot}`, "test", "--bin", "termal"], overWinRoot, true],
    ["launcher preflight: grouped -vZ value boundary with -C= over budget refuses at 68 B", exactWinRoot, ["+nightly", "-vZ", "unstable-options", `-C=${overWinRoot}`, "test", "--bin", "termal"], overWinRoot, true],
    ["launcher preflight: grouped -Z + -qC exact 67 B passes from over-budget cwd", overWinRoot, ["+nightly", "-Z", "unstable-options", "-qC", exactWinRoot, "test", "--bin", "termal"], exactWinRoot, false],
    ["launcher preflight: attached -vZ + -C<dir> exact 67 B passes from over-budget cwd", overWinRoot, ["+nightly", "-vZunstable-options", `-C${exactWinRoot}`, "test", "--bin", "termal"], exactWinRoot, false],
    ["launcher preflight: short -m over budget refuses at 68 B", exactWinRoot, ["test", "-m", `${overWinRoot}\\Cargo.toml`], overWinRoot, true],
    ["launcher preflight: attached -m<path> over budget refuses at 68 B", exactWinRoot, ["test", `-m${overWinRoot}\\Cargo.toml`], overWinRoot, true],
    ["launcher preflight: attached -m=<path> over budget refuses at 68 B", exactWinRoot, ["test", `-m=${overWinRoot}\\Cargo.toml`], overWinRoot, true],
    ["launcher preflight: grouped -qm exact 67 B passes from over-budget cwd", overWinRoot, ["test", "-qm", `${exactWinRoot}\\Cargo.toml`], exactWinRoot, false],
    ["launcher preflight: attached -qm<path> exact 67 B passes from over-budget cwd", overWinRoot, ["test", `-qm${exactWinRoot}\\Cargo.toml`], exactWinRoot, false],
    ["launcher preflight: attached -qm=<path> exact 67 B passes from over-budget cwd", overWinRoot, ["test", `-qm=${exactWinRoot}\\Cargo.toml`], exactWinRoot, false],
    ["launcher preflight: optional --bin does not swallow -m over budget", exactWinRoot, ["test", "--bin", "-m", `${overWinRoot}\\Cargo.toml`], overWinRoot, true],
    ["launcher preflight: post-test -Z overrides global -Z help and refuses 68 B manifest", exactWinRoot, ["+nightly", "-Z", "help", "test", "-Z", "unstable-options", "--manifest-path", `${overWinRoot}\\Cargo.toml`], overWinRoot, true],
    ["launcher preflight: grouped post-test -qZ overrides global -Z help and refuses 68 B manifest", exactWinRoot, ["+nightly", "-Z", "help", "test", "-qZunstable-options", "--manifest-path", `${overWinRoot}\\Cargo.toml`], overWinRoot, true],
    ["launcher preflight: post-test -Z overrides global -Z help and allows 67 B manifest", overWinRoot, ["+nightly", "-Z", "help", "test", "-Z", "unstable-options", "--manifest-path", `${exactWinRoot}\\Cargo.toml`], exactWinRoot, false],
    ["launcher preflight: global -V before alias t refuses 68 B checkout", overWinRoot, ["-V", "t"], overWinRoot, true],
    ["launcher preflight: global --version before alias t refuses 68 B checkout", overWinRoot, ["--version", "t"], overWinRoot, true],
    ["launcher preflight: global --list before alias t refuses 68 B checkout", overWinRoot, ["--list", "t"], overWinRoot, true],
    ["launcher preflight: global --explain before alias t refuses 68 B checkout", overWinRoot, ["--explain", "E0308", "t"], overWinRoot, true],
    ["launcher preflight: global -Z help before alias t refuses 68 B checkout", overWinRoot, ["+nightly", "-Z", "help", "t"], overWinRoot, true],
  ]) {
    const plan = windowsFixtureBudgetPlan({
      root: stageRoot,
      stages: [{ name: "focused", command: "cargo.exe", args: cargoArgs }],
    }, "win32");
    assert.equal(plan.mode, "direct-win32", label);
    assert.equal(plan.repositoryRoots.length, 1, label);
    assert.equal(plan.repositoryRoots[0].path, expectedTarget, label);
    if (expectRefuse) {
      assert.throws(
        () => prepareLauncherTestTemp({
          root: stageRoot,
          repositoryRoots: plan.repositoryRoots,
          env: junctionTempEnv,
          platform: "win32",
          enforceWindowsFixtureBudget: plan.mode,
          fsOps: winFsOps,
        }),
        (error) => {
          assert.match(error.message, /Windows Rust fixture directory budget exceeded for repository-local fixtures \(68 bytes > 67 bytes/u, `${label}: ${error.message}`);
          assert.ok(error.message.includes(`${overWinRoot}\\.tmp`), `${label}: ${error.message}`);
          assert.match(error.message, /shallower checkout/u, `${label}: ${error.message}`);
          return true;
        },
        label,
      );
    } else {
      const prepared = prepareLauncherTestTemp({
        root: stageRoot,
        repositoryRoots: plan.repositoryRoots,
        env: junctionTempEnv,
        platform: "win32",
        enforceWindowsFixtureBudget: plan.mode,
        fsOps: winFsOps,
      });
      cleanupLauncherTestTemp(prepared, { removeRunRoot: true });
    }
  }
  // Short `-m` / `-qm` forms match `--manifest-path` identically, while
  // harness args after `--` and value-option payloads (`-pmh`, `-F...`) do
  // not trigger `-m` or `-h`.
  const longManifestPlan = windowsFixtureBudgetPlan({
    root: exactWinRoot,
    stages: [{ name: "focused", command: "cargo.exe", args: ["test", "--manifest-path", `${overWinRoot}\\Cargo.toml`] }],
  }, "win32");
  for (const shortArgs of [
    ["test", "-m", `${overWinRoot}\\Cargo.toml`],
    ["test", `-m${overWinRoot}\\Cargo.toml`],
    ["test", `-m=${overWinRoot}\\Cargo.toml`],
    ["test", "-qm", `${overWinRoot}\\Cargo.toml`],
    ["test", `-qm${overWinRoot}\\Cargo.toml`],
    ["test", `-qm=${overWinRoot}\\Cargo.toml`],
  ]) {
    const shortPlan = windowsFixtureBudgetPlan({
      root: exactWinRoot,
      stages: [{ name: "focused", command: "cargo.exe", args: shortArgs }],
    }, "win32");
    assert.deepEqual(shortPlan, longManifestPlan, shortArgs.join(" "));
  }
  for (const [label, cargoArgs] of [
    ["harness -m after -- does not override manifest", ["test", "--", "-m", `${overWinRoot}\\Cargo.toml`]],
    ["harness -qh after -- is not Cargo help", ["test", "--", "-qh"]],
    ["-pmh keeps mh as package value, not -m or -h", ["test", "-pmh"]],
    ["-Fh keeps h as feature value, not -h", ["test", "-Fh"]],
    ["-jm keeps m as jobs value, not -m", ["test", "-jm"]],
    ["-qm --no-run consumes --no-run as manifest operand, not --no-run", ["test", "-qm", "--no-run"]],
    ["-Zhelpful is not -Z help", ["-Zhelpful", "test"]],
    ["second -Z help after -Z unstable-options is not global help", ["-Z", "unstable-options", "-Z", "help", "test"]],
    ["subcommand second -Z help after -Z unstable-options is not help", ["test", "-Z", "unstable-options", "-Z", "help"]],
    ["alias t second -Z help after -Z unstable-options is not help", ["t", "-Z", "unstable-options", "-Z", "help"]],
    ["post-test -Z unstable-options overrides global -Z help", ["+nightly", "-Z", "help", "test", "-Z", "unstable-options"]],
  ]) {
    const nonSkipPlan = windowsFixtureBudgetPlan({
      root: exactWinRoot,
      stages: [{ name: "focused", command: "cargo.exe", args: cargoArgs }],
    }, "win32");
    assert.equal(nonSkipPlan.mode, "direct-win32", label);
    assert.equal(nonSkipPlan.repositoryRoots.length, 1, label);
    assert.equal(nonSkipPlan.repositoryRoots[0].path, exactWinRoot, label);
  }
  for (const [label, cargoArgs] of [
    ["global --help test skips repo budget while retaining temp check", ["--help", "test"]],
    ["global -h test skips repo budget while retaining temp check", ["-h", "test"]],
    ["global -qh test skips repo budget while retaining temp check", ["-qh", "test"]],
    ["subcommand grouped test -qh skips repo budget while retaining temp check", ["test", "-qh"]],
    ["subcommand optional --bin -h skips repo budget while retaining temp check", ["test", "--bin", "-h"]],
    ["subcommand first -Z help skips repo budget while retaining temp check", ["test", "-Z", "help"]],
    ["subcommand grouped -qZhelp skips repo budget while retaining temp check", ["test", "-qZhelp"]],
    ["global --version test skips repo budget while retaining temp check", ["--version", "test"]],
    ["global -V test skips repo budget while retaining temp check", ["-V", "test"]],
    ["global -qV test skips repo budget while retaining temp check", ["-qV", "test"]],
    ["global --list test skips repo budget while retaining temp check", ["--list", "test"]],
    ["global --explain E0308 test skips repo budget while retaining temp check", ["--explain", "E0308", "test"]],
    ["first -Z help before -Z unstable-options skips repo budget", ["-Z", "help", "-Z", "unstable-options", "test"]],
    ["attached -Zhelp skips repo budget", ["-Zhelp", "test"]],
    ["attached -Z=help skips repo budget", ["-Z=help", "test"]],
    ["grouped -vZhelp skips repo budget", ["-vZhelp", "test"]],
    ["reverse -Z unstable-options test -Z help skips repo budget while retaining temp check", ["+nightly", "-Z", "unstable-options", "test", "-Z", "help"]],
    ["harness -- -Z unstable-options does not override global -Z help", ["+nightly", "-Z", "help", "test", "--", "-Z", "unstable-options"]],
    ["unconditional -V test is not overridden by post-test -Z", ["+nightly", "-V", "test", "-Z", "unstable-options"]],
    ["unconditional --list test is not overridden by post-test -Z", ["+nightly", "--list", "test", "-Z", "unstable-options"]],
    ["unconditional --explain test is not overridden by post-test -Z", ["+nightly", "--explain", "E0308", "test", "-Z", "unstable-options"]],
    ["global -h before alias t skips repo budget while retaining temp check", ["-h", "t"]],
    ["global --help before alias t skips repo budget while retaining temp check", ["--help", "t"]],
    ["global -qh before alias t skips repo budget while retaining temp check", ["-qh", "t"]],
    ["post-alias t -qh skips repo budget while retaining temp check", ["t", "-qh"]],
    ["post-alias t -Z help skips repo budget while retaining temp check", ["t", "-Z", "help"]],
    ["reverse -Z unstable-options t -Z help skips repo budget while retaining temp check", ["+nightly", "-Z", "unstable-options", "t", "-Z", "help"]],
  ]) {
    const helpPlan = windowsFixtureBudgetPlan({
      root: overWinRoot,
      stages: [{ name: "focused", command: "cargo.exe", args: cargoArgs }],
    }, "win32");
    assert.equal(helpPlan.mode, "direct-win32", label);
    assert.equal(helpPlan.hasDirectWin32, true, label);
    assert.deepEqual(helpPlan.repositoryRoots, [], label);
    const prepared = prepareLauncherTestTemp({
      root: overWinRoot,
      repositoryRoots: helpPlan.repositoryRoots,
      env: junctionTempEnv,
      platform: "win32",
      enforceWindowsFixtureBudget: helpPlan.mode,
      fsOps: winFsOps,
    });
    cleanupLauncherTestTemp(prepared, { removeRunRoot: true });
    assert.throws(
      () => prepareLauncherTestTemp({
        root: overWinRoot,
        repositoryRoots: helpPlan.repositoryRoots,
        env: { TERMAL_TEST_USER_TEMP: overUserTemp },
        platform: "win32",
        enforceWindowsFixtureBudget: helpPlan.mode,
        fsOps: winFsOps,
      }),
      (error) => {
        assert.match(error.message, /Windows Rust fixture directory budget exceeded \(/u, `${label}: ${error.message}`);
        assert.doesNotMatch(error.message, /for repository-local fixtures/u, `${label}: ${error.message}`);
        return true;
      },
      `${label}: must still refuse over-budget user temp`,
    );
  }
  for (const [label, cargoArgs] of [
    ["-C=-h operand is not global help", ["+nightly", "-Z", "unstable-options", "-C=-h", "test"]],
    ["-qC=-h operand is not global help", ["+nightly", "-Z", "unstable-options", "-qC=-h", "test"]],
  ]) {
    const operandPlan = windowsFixtureBudgetPlan({
      root: overWinRoot,
      stages: [{ name: "focused", command: "cargo.exe", args: cargoArgs }],
    }, "win32");
    assert.equal(operandPlan.mode, "direct-win32", label);
    assert.equal(operandPlan.repositoryRoots.length, 1, label);
    assert.equal(operandPlan.repositoryRoots[0].path, `${overWinRoot}\\-h`, label);
  }
  // MSYS `rawArg` preserves full attached token for `-qC/c/...` / `-qm/c/...`
  // and separate operand for `-qC /c/...` / `-qm /c/...` under `MSYS2_ARG_CONV_EXCL`.
  for (const [label, excl, cargoArgs, expectedPath] of [
    ["attached -qC MSYS rawArg", "-qC", ["+nightly", "-Z", "unstable-options", `-qC${overMsysPath}`, "test"], win32Path.resolve(exactWinRoot, overMsysPath)],
    ["split -qC MSYS rawArg", "/c/", ["+nightly", "-Z", "unstable-options", "-qC", overMsysPath, "test"], win32Path.resolve(exactWinRoot, overMsysPath)],
    ["attached -qm MSYS rawArg", "-qm", ["test", `-qm${overMsysPath}/Cargo.toml`], win32Path.dirname(win32Path.resolve(exactWinRoot, `${overMsysPath}/Cargo.toml`))],
    ["split -qm MSYS rawArg", "/c/", ["test", "-qm", `${overMsysPath}/Cargo.toml`], win32Path.dirname(win32Path.resolve(exactWinRoot, `${overMsysPath}/Cargo.toml`))],
  ]) {
    const msysPlan = windowsFixtureBudgetPlan({
      root: exactWinRoot,
      stages: [{ name: "focused", command: "env.exe", args: [`MSYS2_ARG_CONV_EXCL=${excl}`, "cargo.exe", ...cargoArgs] }],
    }, "win32");
    assert.equal(msysPlan.repositoryRoots.length, 1, label);
    assert.equal(msysPlan.repositoryRoots[0].path, expectedPath, label);
  }

  // Literal single-command `sh`/`bash -c` executing `cargo` / `cargo.exe test`
  // feeds into the shared direct Cargo path (matching direct Cargo plans,
  // preserving cwd/env ordering without double `-C`, MSYS + `MSYS2_ARG_CONV_EXCL`
  // on Win32, wrapper precedence, negative controls, and WSL `cargo.exe` vs
  // Linux `cargo` + `stageUsesDirectWin32Interop` / `wslDirectWin32StageEnvConflict`).
  const directWin32Plan = windowsFixtureBudgetPlan({
    root: overWinRoot,
    stages: [{ name: "focused", command: "cargo.exe", args: ["test", "--bin", "termal"] }],
  }, "win32");
  for (const [label, command, script] of [
    ["bash.exe exec cargo.exe", "bash.exe", "exec cargo.exe test --bin termal"],
    ["bash.exe exec -- cargo.exe", "bash.exe", "exec -- cargo.exe test --bin termal"],
    ["Git for Windows sh.exe exec -- cargo.exe", "sh.exe", "exec -- cargo.exe test --bin termal"],
    ["bash.exe exec -l cargo.exe", "bash.exe", "exec -l cargo.exe test --bin termal"],
    ["bash.exe exec -a alias cargo.exe", "bash.exe", "exec -a alias cargo.exe test --bin termal"],
    ["bash.exe exec -aalias cargo.exe", "bash.exe", "exec -aalias cargo.exe test --bin termal"],
    ["bash.exe exec -a -- cargo.exe", "bash.exe", "exec -a -- cargo.exe test --bin termal"],
    ["bash.exe exec -a -- -- cargo.exe", "bash.exe", "exec -a -- -- cargo.exe test --bin termal"],
    ["bash.exe exec -a -c cargo.exe does not clear env", "bash.exe", "exec -a -c cargo.exe test --bin termal"],
  ]) {
    const shellCargoWin32Plan = windowsFixtureBudgetPlan({
      root: overWinRoot,
      stages: [{ name: "focused", command, args: ["-c", script] }],
    }, "win32");
    assert.deepEqual(shellCargoWin32Plan, directWin32Plan, label);
  }
  const execTerminatorPlan = windowsFixtureBudgetPlan({
    root: overWinRoot,
    stages: [{ name: "focused", command: "bash.exe", args: ["-c", "exec -- cargo.exe test --bin termal"] }],
  }, "win32");
  assert.throws(
    () => prepareLauncherTestTemp({
      root: overWinRoot,
      repositoryRoots: execTerminatorPlan.repositoryRoots,
      directTempStages: execTerminatorPlan.directTempStages,
      env: junctionTempEnv,
      platform: "win32",
      enforceWindowsFixtureBudget: execTerminatorPlan.mode,
      fsOps: winFsOps,
    }),
    (error) => {
      assert.match(error.message, /Windows Rust fixture directory budget exceeded for repository-local fixtures \(68 bytes > 67 bytes/u, error.message);
      assert.ok(error.message.includes(`${overWinRoot}\\.tmp`), error.message);
      assert.match(error.message, /shallower checkout/u, error.message);
      return true;
    },
  );
  const shellCargoExactPlan = windowsFixtureBudgetPlan({
    root: exactWinRoot,
    stages: [{ name: "focused", command: "bash.exe", args: ["-c", "exec -- cargo.exe test --bin termal"] }],
  }, "win32");
  const shellCargoExactPrepared = prepareLauncherTestTemp({
    root: exactWinRoot,
    repositoryRoots: shellCargoExactPlan.repositoryRoots,
    directTempStages: shellCargoExactPlan.directTempStages,
    env: junctionTempEnv,
    platform: "win32",
    enforceWindowsFixtureBudget: shellCargoExactPlan.mode,
    fsOps: winFsOps,
  });
  cleanupLauncherTestTemp(shellCargoExactPrepared, { removeRunRoot: true });

  // Bash `exec --` also works for `scripts/test-rust.sh` wrapper invocations,
  // `exec -- env -C`, `--no-run`/`--help`/`-- --no-run`, and `exec -c` clears
  // earlier inline assignments before any inner `env` restores them.
  assert.deepEqual(
    windowsFixtureBudgetPlan({
      root: exactWinRoot,
      stages: [{ name: "focused", command: "bash.exe", args: ["-c", "exec -- scripts/test-rust.sh --bin termal"] }],
    }, "win32"),
    windowsFixtureBudgetPlan({
      root: exactWinRoot,
      stages: [{ name: "focused", command: "bash.exe", args: ["-c", "exec scripts/test-rust.sh --bin termal"] }],
    }, "win32"),
    "bash exec -- scripts/test-rust.sh matches exec scripts/test-rust.sh",
  );
  assert.deepEqual(
    windowsFixtureBudgetPlan({
      root: exactWinRoot,
      stages: [{ name: "focused", command: "bash.exe", args: ["-c", "exec -- env -C /c/a cargo.exe test"] }],
    }, "win32"),
    windowsFixtureBudgetPlan({
      root: exactWinRoot,
      stages: [{ name: "focused", command: "bash.exe", args: ["-c", "exec env -C /c/a cargo.exe test"] }],
    }, "win32"),
    "bash exec -- env -C matches exec env -C",
  );
  const execClearMsysPlan = windowsFixtureBudgetPlan({
    root: exactWinRoot,
    stages: [{ name: "focused", command: "bash.exe", args: ["-c", `MSYS2_ARG_CONV_EXCL=/c/ exec -c -- cargo.exe test --manifest-path ${overMsysPath}/Cargo.toml`] }],
  }, "win32");
  assert.equal(execClearMsysPlan.repositoryRoots[0].path, overWinRoot);
  assert.equal(execClearMsysPlan.repositoryRoots[0].msysCargoSteps, undefined);
  assert.equal(execClearMsysPlan.repositoryRoots[0].envOverrides?.clear, true);
  assert.deepEqual(execClearMsysPlan.repositoryRoots[0].envOverrides?.set, {});
  const execClearThenInnerEnvPlan = windowsFixtureBudgetPlan({
    root: exactWinRoot,
    stages: [{ name: "focused", command: "bash.exe", args: ["-c", `MSYS2_ARG_CONV_EXCL=/d/ exec -c -- env MSYS2_ARG_CONV_EXCL=/c/ cargo.exe test --manifest-path ${overMsysPath}/Cargo.toml`] }],
  }, "win32");
  assert.equal(execClearThenInnerEnvPlan.repositoryRoots[0].path, win32Path.dirname(win32Path.resolve(exactWinRoot, `${overMsysPath}/Cargo.toml`)));
  assert.equal(execClearThenInnerEnvPlan.repositoryRoots[0].envOverrides?.clear, true);
  assert.equal(execClearThenInnerEnvPlan.repositoryRoots[0].envOverrides?.set?.MSYS2_ARG_CONV_EXCL, "/c/");

  // Win32 parity for `cargo` without `.exe`, `--no-run`, `--help`, `-Z`
  // precedence, `-- --no-run`, chained outer/inner `-C` without double apply,
  // and MSYS conversion / `MSYS2_ARG_CONV_EXCL` on the shell itself.
  for (const [label, shellStage, directStage] of [
    [
      "shell exec cargo without .exe",
      { name: "focused", command: "bash.exe", args: ["-c", "exec cargo test --bin termal"] },
      { name: "focused", command: "cargo", args: ["test", "--bin", "termal"] },
    ],
    [
      "shell exec cargo.exe --no-run",
      { name: "focused", command: "bash.exe", args: ["-c", "exec cargo.exe test --no-run"] },
      { name: "focused", command: "cargo.exe", args: ["test", "--no-run"] },
    ],
    [
      "shell exec cargo.exe --help",
      { name: "focused", command: "bash.exe", args: ["-c", "exec cargo.exe test --help"] },
      { name: "focused", command: "cargo.exe", args: ["test", "--help"] },
    ],
    [
      "shell exec cargo.exe post-test -Z overrides global -Z help",
      { name: "focused", command: "bash.exe", args: ["-c", "exec cargo.exe +nightly -Z help test -Z unstable-options"] },
      { name: "focused", command: "cargo.exe", args: ["+nightly", "-Z", "help", "test", "-Z", "unstable-options"] },
    ],
    [
      "shell exec cargo.exe libtest -- --no-run",
      { name: "focused", command: "bash.exe", args: ["-c", "exec cargo.exe test -- --no-run"] },
      { name: "focused", command: "cargo.exe", args: ["test", "--", "--no-run"] },
    ],
  ]) {
    assert.deepEqual(
      windowsFixtureBudgetPlan({ root: overWinRoot, stages: [shellStage] }, "win32"),
      windowsFixtureBudgetPlan({ root: overWinRoot, stages: [directStage] }, "win32"),
      label,
    );
  }
  const chainedShellChdirPlan = windowsFixtureBudgetPlan({
    root: exactWinRoot,
    stages: [{ name: "focused", command: "env.exe", args: ["-C", "/c/a", "bash.exe", "-c", "exec env -C b cargo.exe test"] }],
  }, "win32");
  assert.equal(chainedShellChdirPlan.repositoryRoots.length, 1);
  assert.equal(chainedShellChdirPlan.repositoryRoots[0].path, "C:\\a\\b");
  assert.deepEqual(chainedShellChdirPlan.repositoryRoots[0].envChdirDirs, ["C:\\a", "C:\\a\\b"]);
  const chainedCargoChdirPlan = windowsFixtureBudgetPlan({
    root: exactWinRoot,
    stages: [{ name: "focused", command: "env.exe", args: ["-C", "/c/a", "bash.exe", "-c", "exec cargo.exe +nightly -Z unstable-options -C b test"] }],
  }, "win32");
  assert.equal(chainedCargoChdirPlan.repositoryRoots.length, 1);
  assert.equal(chainedCargoChdirPlan.repositoryRoots[0].path, "C:\\a\\b");
  assert.deepEqual(chainedCargoChdirPlan.repositoryRoots[0].envChdirDirs, ["C:\\a"]);
  const shellMsysConvertPlan = windowsFixtureBudgetPlan({
    root: exactWinRoot,
    stages: [{ name: "focused", command: "bash.exe", args: ["-c", `exec cargo.exe test --manifest-path ${overMsysPath}/Cargo.toml`] }],
  }, "win32");
  assert.equal(shellMsysConvertPlan.repositoryRoots[0].path, overWinRoot);
  assert.ok(Array.isArray(shellMsysConvertPlan.repositoryRoots[0].msysCargoSteps));
  const shellMsysExclPlan = windowsFixtureBudgetPlan({
    root: exactWinRoot,
    stages: [{ name: "focused", command: "bash.exe", args: ["-c", `MSYS2_ARG_CONV_EXCL=/c/ exec cargo.exe test --manifest-path ${overMsysPath}/Cargo.toml`] }],
  }, "win32");
  assert.equal(shellMsysExclPlan.repositoryRoots[0].path, win32Path.dirname(win32Path.resolve(exactWinRoot, `${overMsysPath}/Cargo.toml`)));
  assert.equal(shellMsysExclPlan.repositoryRoots[0].msysCargoSteps, undefined);
  const wrapperPrecedencePlan = windowsFixtureBudgetPlan({
    root: exactWinRoot,
    stages: [
      { name: "focused", command: "bash.exe", args: ["-c", "exec cargo.exe test --bin termal"] },
      { name: "focused", command: "bash.exe", args: ["scripts/test-rust.sh", "--bin", "termal"] },
    ],
  }, "win32");
  assert.equal(wrapperPrecedencePlan.mode, "wrapper");
  assert.equal(wrapperPrecedencePlan.hasDirectWin32, true);
  for (const [label, stage] of [
    ["syntax-only bash -n -c exec cargo.exe test", { name: "focused", command: "bash.exe", args: ["-n", "-c", "exec cargo.exe test"] }],
    ["plain echo cargo.exe test", { name: "focused", command: "bash.exe", args: ["-c", "echo cargo.exe test"] }],
    ["compound cd ui && cargo.exe test", { name: "focused", command: "bash.exe", args: ["-c", "cd ui && cargo.exe test"] }],
    ["variable expansion exec $CARGO test", { name: "focused", command: "bash.exe", args: ["-c", 'exec "$CARGO" test'] }],
    ["exec -- -- cargo.exe test rejects second --", { name: "focused", command: "bash.exe", args: ["-c", "exec -- -- cargo.exe test"] }],
    ["exec FOO=1 cargo.exe test rejects assignment after exec", { name: "focused", command: "bash.exe", args: ["-c", "exec FOO=1 cargo.exe test"] }],
    ["exec exec cargo.exe test rejects repeated exec", { name: "focused", command: "bash.exe", args: ["-c", "exec exec cargo.exe test"] }],
    ["exec -x cargo.exe test rejects unknown option", { name: "focused", command: "bash.exe", args: ["-c", "exec -x cargo.exe test"] }],
    ["exec --unknown cargo.exe test rejects unknown long option", { name: "focused", command: "bash.exe", args: ["-c", "exec --unknown cargo.exe test"] }],
    ["exec - cargo.exe test rejects lone hyphen", { name: "focused", command: "bash.exe", args: ["-c", "exec - cargo.exe test"] }],
    ["exec -a missing operand", { name: "focused", command: "bash.exe", args: ["-c", "exec -a"] }],
    ["exec -- missing command", { name: "focused", command: "bash.exe", args: ["-c", "exec --"] }],
    ["exec alone missing command", { name: "focused", command: "bash.exe", args: ["-c", "exec"] }],
  ]) {
    const negPlan = windowsFixtureBudgetPlan({ root: overWinRoot, stages: [stage] }, "win32");
    assert.equal(negPlan.mode, false, label);
    assert.deepEqual(negPlan.repositoryRoots, [], label);
    assert.equal(stageUsesDirectWin32Interop({ ...stage, command: "bash" }), false, label);
  }

  // WSL (`linux`): `sh`/`bash -c` distinguishes Windows `cargo.exe` from Linux
  // `cargo` consistently across plan, `stageUsesDirectWin32Interop`, and
  // `wslDirectWin32StageEnvConflict`, applies Bash `exec` options to `bash`
  // (not plain POSIX `/bin/sh`), and preserves ordered `posixChdirs`.
  const wslShellWinCargo = { name: "focused", command: "bash", args: ["-c", "exec cargo.exe test --bin termal"] };
  const wslBashExecTermCargo = { name: "focused", command: "bash", args: ["-c", "exec -- cargo.exe test --bin termal"] };
  const wslPosixShPlainExec = { name: "focused", command: "/bin/sh", args: ["-c", "exec cargo.exe test --bin termal"] };
  const wslPosixShBashExec = { name: "focused", command: "/bin/sh", args: ["-c", "exec -- cargo.exe test --bin termal"] };
  const wslShellLinuxCargo = { name: "focused", command: "bash", args: ["-c", "exec cargo test --bin termal"] };
  for (const [label, stage] of [
    ["WSL bash exec cargo.exe", wslShellWinCargo],
    ["WSL bash exec -- cargo.exe", wslBashExecTermCargo],
    ["WSL /bin/sh plain exec cargo.exe", wslPosixShPlainExec],
    ["WSL bash exec -a -c cargo.exe (no clear)", { name: "focused", command: "bash", args: ["-c", "exec -a -c cargo.exe test --bin termal"] }],
  ]) {
    const plan = windowsFixtureBudgetPlan({ root: "/mnt/c/short", stages: [stage] }, "linux");
    assert.equal(plan.mode, "direct-win32", label);
    assert.equal(plan.hasDirectWin32, true, label);
    assert.equal(stageUsesDirectWin32Interop(stage), true, label);
    assert.equal(wslDirectWin32StageEnvConflict(stage), undefined, label);
  }
  const wslPosixShTermPlan = windowsFixtureBudgetPlan({ root: "/mnt/c/short", stages: [wslPosixShBashExec] }, "linux");
  assert.equal(wslPosixShTermPlan.mode, false, "plain POSIX /bin/sh must not assume Bash exec -- on Linux/WSL");
  assert.equal(stageUsesDirectWin32Interop(wslPosixShBashExec), false);
  const wslShellLinuxPlan = windowsFixtureBudgetPlan({ root: "/mnt/c/short", stages: [wslShellLinuxCargo] }, "linux");
  assert.equal(wslShellLinuxPlan.mode, "direct");
  assert.equal(wslShellLinuxPlan.hasDirectWin32, undefined);
  assert.equal(stageUsesDirectWin32Interop(wslShellLinuxCargo), false);
  assert.equal(wslDirectWin32StageEnvConflict({ name: "focused", command: "bash", args: ["-c", "WSLENV=OTHER exec cargo test"] }), undefined);
  assert.equal(wslDirectWin32StageEnvConflict({ name: "focused", command: "bash", args: ["-c", "WSLENV=OTHER exec scripts/test-rust.sh"] }), undefined);
  const wslChainedPosixPlan = windowsFixtureBudgetPlan({
    root: "/mnt/c/short",
    stages: [{ name: "focused", command: "env", args: ["-C", "link-deep", "bash", "-c", "exec -- env -C .. cargo.exe test"] }],
  }, "linux");
  assert.equal(wslChainedPosixPlan.mode, "direct-win32");
  assert.deepEqual(wslChainedPosixPlan.repositoryRoots[0].posixChdirs, ["link-deep", ".."]);
  for (const [label, stage, expectedOp, expectedVar] of [
    ["WSL shell inline WSLENV conflict", { name: "focused", command: "bash", args: ["-c", "WSLENV=OTHER exec cargo.exe test"] }, /assign/u, /WSLENV/u],
    ["WSL shell inline TERMAL_TEST_USER_TEMP conflict", { name: "focused", command: "bash", args: ["-c", "TERMAL_TEST_USER_TEMP=C:\\bad exec -- cargo.exe test"] }, /assign/u, /TERMAL_TEST_USER_TEMP/u],
    ["WSL shell inner env -u TEMP conflict", { name: "focused", command: "bash", args: ["-c", "exec -- env -u TEMP cargo.exe test"] }, /unset/u, /\bTEMP\b/u],
    ["WSL outer env -i before bash -c exec cargo.exe", { name: "focused", command: "env", args: ["-i", "bash", "-c", "exec cargo.exe test"] }, /clear/u, /WSLENV/u],
    ["WSL bash exec -c clear conflict", { name: "focused", command: "bash", args: ["-c", "exec -c cargo.exe test"] }, /clear/u, /WSLENV/u],
    ["WSL bash grouped exec -cl -- clear conflict", { name: "focused", command: "bash", args: ["-c", "FOO=1 exec -cl -- cargo.exe test"] }, /clear/u, /WSLENV/u],
    ["WSL bash grouped exec -ca foo clear conflict", { name: "focused", command: "bash", args: ["-c", "exec -ca foo cargo.exe test"] }, /clear/u, /WSLENV/u],
  ]) {
    assert.equal(stageUsesDirectWin32Interop(stage), true, label);
    const conflict = wslDirectWin32StageEnvConflict(stage);
    assert.ok(conflict && expectedOp.test(conflict.operation) && expectedVar.test(conflict.variable), `${label}: ${JSON.stringify(conflict)}`);
  }

  // Ambiguous MSYS POSIX root (`/tmp/deep`), missing directory (`/c/missing`),
  // and regular file target (`C:\<exact>\Cargo.toml`) refuse explicitly instead
  // of being silently skipped.
  for (const [label, chdirArg, expectedPattern] of [
    ["ambiguous MSYS /tmp/deep", "/tmp/deep", /cannot unambiguously translate MSYS POSIX path/u],
    ["missing MSYS /c/missing", "/c/missing", /directory does not exist/u],
    ["regular file env -C target", `${exactWinRoot}\\Cargo.toml`, /not a directory/u],
  ]) {
    const plan = windowsFixtureBudgetPlan({
      root: exactWinRoot,
      stages: [{ name: "focused", command: "env.exe", args: ["-C", chdirArg, "cargo.exe", "test"] }],
    }, "win32");
    assert.throws(
      () => prepareLauncherTestTemp({
        root: exactWinRoot,
        repositoryRoots: plan.repositoryRoots,
        env: { TERMAL_TEST_USER_TEMP: userTemp },
        platform: "win32",
        enforceWindowsFixtureBudget: plan.mode,
        fsOps: winFsOps,
      }),
      expectedPattern,
      label,
    );
  }

  // Nested Win32 shell recursion (`env.exe -C <outer> bash.exe -c 'exec bash ...'`)
  // must preserve outer `env -C` validation state (ordered `envChdirDirs` and
  // the first resolution error) rather than dropping it behind a valid inner cwd.
  for (const [label, outerChdir, innerCmd, expectedPattern] of [
    ["nested outer /tmp/deep", "/tmp/deep", "exec bash scripts/test-rust.sh", /cannot unambiguously translate MSYS POSIX path/u],
    ["nested outer /tmp/deep with valid inner env -C", "/tmp/deep", `exec env -C ${exactWinRoot.replaceAll("\\", "/")} bash scripts/test-rust.sh`, /cannot unambiguously translate MSYS POSIX path/u],
    ["nested outer missing dir", "C:\\missing", `exec env -C ${exactWinRoot.replaceAll("\\", "/")} bash scripts/test-rust.sh`, /directory does not exist/u],
    ["nested outer regular file", `${exactWinRoot}\\Cargo.toml`, "exec bash scripts/test-rust.sh", /not a directory/u],
    ["nested outer mismatched drive-relative", "D:sub", "exec bash scripts/test-rust.sh", /drive-relative Windows checkout target/u],
    [
      "nested outer drive-relative beats later manifest drive-relative",
      "D:missing",
      `exec env -C ${exactWinRoot.replaceAll("\\", "/")} bash scripts/test-rust.sh --manifest-path E:Cargo.toml`,
      /drive-relative Windows checkout target D:missing/u,
    ],
  ]) {
    const nestedPlan = windowsFixtureBudgetPlan({
      root: exactWinRoot,
      stages: [{ name: "focused", command: "env.exe", args: ["-C", outerChdir, "bash.exe", "-c", innerCmd] }],
    }, "win32");
    assert.throws(
      () => prepareLauncherTestTemp({
        root: exactWinRoot,
        repositoryRoots: nestedPlan.repositoryRoots,
        wrapperInteropRoots: nestedPlan.wrapperInteropRoots,
        env: { TERMAL_TEST_USER_TEMP: userTemp },
        platform: "win32",
        enforceWindowsFixtureBudget: nestedPlan.mode,
        fsOps: winFsOps,
      }),
      expectedPattern,
      label,
    );
  }

  // Valid nested Win32 `env.exe -C /c/<exact> bash.exe -c 'exec bash scripts/test-rust.sh'`
  // keeps exact ordered `envChdirDirs` without duplicating and passes at 67 B.
  const nestedExactPlan = windowsFixtureBudgetPlan({
    root: exactWinRoot,
    stages: [{ name: "focused", command: "env.exe", args: ["-C", exactMsysPath, "bash.exe", "-c", "exec bash scripts/test-rust.sh"] }],
  }, "win32");
  assert.equal(nestedExactPlan.repositoryRoots.length, 1);
  assert.equal(nestedExactPlan.repositoryRoots[0].path, exactWinRoot);
  assert.deepEqual(nestedExactPlan.repositoryRoots[0].envChdirDirs, [exactWinRoot]);
  if (process.platform === "win32") {
    const prepared = prepareLauncherTestTemp({
      root: exactWinRoot,
      repositoryRoots: nestedExactPlan.repositoryRoots,
      wrapperInteropRoots: nestedExactPlan.wrapperInteropRoots,
      env: { TERMAL_TEST_USER_TEMP: winShortUserTemp },
      platform: "win32",
      enforceWindowsFixtureBudget: nestedExactPlan.mode,
      fsOps: winFsOps,
    });
    cleanupLauncherTestTemp(prepared, { removeRunRoot: true });
  }

  // Recognized MSYS `env -C /c/<exact> cargo.exe test --manifest-path /d/<over>/Cargo.toml`
  // refuses the 68-byte D-drive checkout, while outer `MSYS2_ARG_CONV_EXCL=*`
  // disables conversion (leaving `C:\d\...`) unless `-u MSYS2_ARG_CONV_EXCL`
  // re-enables it.
  const dOverManifestPlan = windowsFixtureBudgetPlan({
    root: exactWinRoot,
    stages: [{
      name: "focused",
      command: "env.exe",
      args: ["-C", exactMsysPath, "cargo.exe", "test", "--manifest-path", `${dOverMsysPath}/Cargo.toml`],
    }],
  }, "win32");
  assert.throws(
    () => prepareLauncherTestTemp({
      root: exactWinRoot,
      repositoryRoots: dOverManifestPlan.repositoryRoots,
      env: { TERMAL_TEST_USER_TEMP: userTemp },
      platform: "win32",
      enforceWindowsFixtureBudget: dOverManifestPlan.mode,
      fsOps: winFsOps,
    }),
    new RegExp(`68 bytes > 67 bytes for ${dOverWinRoot.replaceAll("\\", "\\\\")}\\\\\\.tmp`, "u"),
    "MSYS env -> cargo.exe --manifest-path /d/<over> must refuse on D: drive",
  );
  const dOverExclPrepared = prepareLauncherTestTemp({
    root: exactWinRoot,
    repositoryRoots: dOverManifestPlan.repositoryRoots,
    env: { TERMAL_TEST_USER_TEMP: winShortUserTemp ?? userTemp, MSYS2_ARG_CONV_EXCL: "*" },
    platform: "win32",
    enforceWindowsFixtureBudget: dOverManifestPlan.mode,
    fsOps: winFsOps,
  });
  cleanupLauncherTestTemp(dOverExclPrepared, { removeRunRoot: true });
  const dOverUnsetExclPlan = windowsFixtureBudgetPlan({
    root: exactWinRoot,
    stages: [{
      name: "focused",
      command: "env.exe",
      args: ["-u", "MSYS2_ARG_CONV_EXCL", "-C", exactMsysPath, "cargo.exe", "test", "--manifest-path", `${dOverMsysPath}/Cargo.toml`],
    }],
  }, "win32");
  assert.throws(
    () => prepareLauncherTestTemp({
      root: exactWinRoot,
      repositoryRoots: dOverUnsetExclPlan.repositoryRoots,
      env: { TERMAL_TEST_USER_TEMP: userTemp, MSYS2_ARG_CONV_EXCL: "*" },
      platform: "win32",
      enforceWindowsFixtureBudget: dOverUnsetExclPlan.mode,
      fsOps: winFsOps,
    }),
    new RegExp(`68 bytes > 67 bytes for ${dOverWinRoot.replaceAll("\\", "\\\\")}\\\\\\.tmp`, "u"),
    "env -u MSYS2_ARG_CONV_EXCL must re-enable MSYS manifest conversion",
  );

  // An unresolved `env -C D:repo` from a `C:` checkout is terminal even when
  // outer `MSYS2_ARG_CONV_EXCL=*` is set and a short `C:\c\project` exists:
  // preflight must omit `msysCargoSteps` and refuse citing `D:repo`.
  const unresolvedEnvChdirWithExclPlan = windowsFixtureBudgetPlan({
    root: exactWinRoot,
    stages: [{
      name: "focused",
      command: "env.exe",
      args: ["-C", "D:repo", "cargo.exe", "test", "--manifest-path", "/c/project/Cargo.toml"],
    }],
  }, "win32");
  assert.equal(unresolvedEnvChdirWithExclPlan.repositoryRoots.length, 1);
  assert.equal(unresolvedEnvChdirWithExclPlan.repositoryRoots[0].msysCargoSteps, undefined);
  assert.equal(unresolvedEnvChdirWithExclPlan.repositoryRoots[0].unresolvedDriveRelative?.target, "D:repo");
  assert.throws(
    () => prepareLauncherTestTemp({
      root: exactWinRoot,
      repositoryRoots: unresolvedEnvChdirWithExclPlan.repositoryRoots,
      env: { TERMAL_TEST_USER_TEMP: winShortUserTemp ?? userTemp, MSYS2_ARG_CONV_EXCL: "*" },
      platform: "win32",
      enforceWindowsFixtureBudget: unresolvedEnvChdirWithExclPlan.mode,
      fsOps: winFsOps,
    }),
    /cannot resolve drive-relative Windows checkout target D:repo/u,
    "outer MSYS2_ARG_CONV_EXCL=* must never erase unresolved env -C D:repo",
  );

  // Conversely, when `env -C` resolves cleanly to an absolute `D:` base and a
  // Cargo operand `-C /c/sub` would trigger a Cargo-level `D:Cargo.toml`
  // drive-relative mismatch without exclusion, outer `MSYS2_ARG_CONV_EXCL=*`
  // keeps `/c/sub` on `D:` so `D:Cargo.toml` resolves on `D:` without a false
  // drive-relative refusal.
  const cargoOperandExclPlan = windowsFixtureBudgetPlan({
    root: exactWinRoot,
    stages: [{
      name: "focused",
      command: "env.exe",
      args: ["-C", dOverMsysPath, "cargo.exe", "-C", "/c/sub", "test", "--manifest-path", "D:Cargo.toml"],
    }],
  }, "win32");
  assert.equal(cargoOperandExclPlan.repositoryRoots.length, 1);
  assert.ok(Array.isArray(cargoOperandExclPlan.repositoryRoots[0].msysCargoSteps));
  assert.throws(
    () => prepareLauncherTestTemp({
      root: exactWinRoot,
      repositoryRoots: cargoOperandExclPlan.repositoryRoots,
      env: { TERMAL_TEST_USER_TEMP: userTemp },
      platform: "win32",
      enforceWindowsFixtureBudget: cargoOperandExclPlan.mode,
      fsOps: winFsOps,
    }),
    /cannot resolve drive-relative Windows checkout target D:Cargo\.toml/u,
    "without exclusion, -C /c/sub switches to C: so D:Cargo.toml is unresolved",
  );
  const cargoOperandExclPrepared = prepareLauncherTestTemp({
    root: exactWinRoot,
    repositoryRoots: cargoOperandExclPlan.repositoryRoots,
    env: { TERMAL_TEST_USER_TEMP: winShortUserTemp ?? userTemp, MSYS2_ARG_CONV_EXCL: "*" },
    platform: "win32",
    enforceWindowsFixtureBudget: cargoOperandExclPlan.mode,
    fsOps: winFsOps,
  });
  cleanupLauncherTestTemp(cargoOperandExclPrepared, { removeRunRoot: true });

  // Native Git Bash wrapper preflight honors effective MSYS2_ARG_CONV_EXCL
  // (inline stage overrides over inherited outer env, including unset/clear)
  // against the whole raw manifest operand before conversion and target
  // selection: `C:\c\alias` resolves to the 67-byte canonical checkout while
  // `C:\alias` resolves to the 68-byte canonical checkout.
  const overAliasBudgetPattern = new RegExp(
    `68 bytes > 67 bytes for ${overWinRoot.replaceAll("\\", "\\\\")}\\\\\\.tmp`,
    "u",
  );
  const wrapperMsysCases = [
    {
      label: "inline MSYS2_ARG_CONV_EXCL=--manifest-path= keeps --manifest-path=/c/alias on C:\\c\\alias (67 B)",
      stage: {
        name: "focused",
        command: "bash.exe",
        args: ["-c", "MSYS2_ARG_CONV_EXCL=--manifest-path= exec scripts/test-rust.sh --manifest-path=/c/alias/Cargo.toml"],
      },
      outerEnv: {},
      expectedStaticPath: "C:\\c\\alias",
      expectPass: true,
    },
    {
      label: "outer MSYS2_ARG_CONV_EXCL=--manifest-path= keeps --manifest-path=/c/alias on C:\\c\\alias (67 B)",
      stage: {
        name: "focused",
        command: "bash.exe",
        args: ["-c", "exec scripts/test-rust.sh --manifest-path=/c/alias/Cargo.toml"],
      },
      outerEnv: { MSYS2_ARG_CONV_EXCL: "--manifest-path=" },
      expectedStaticPath: "C:\\alias",
      expectPass: true,
    },
    {
      label: "env -u MSYS2_ARG_CONV_EXCL re-enables conversion to C:\\alias (68 B refusal)",
      stage: {
        name: "focused",
        command: "env.exe",
        args: ["-u", "MSYS2_ARG_CONV_EXCL", "bash.exe", "-c", "exec scripts/test-rust.sh --manifest-path=/c/alias/Cargo.toml"],
      },
      outerEnv: { MSYS2_ARG_CONV_EXCL: "--manifest-path=" },
      expectedStaticPath: "C:\\alias",
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "env -i clears MSYS2_ARG_CONV_EXCL and converts to C:\\alias (68 B refusal)",
      stage: {
        name: "focused",
        command: "env.exe",
        args: ["-i", "bash.exe", "-c", "exec scripts/test-rust.sh --manifest-path=/c/alias/Cargo.toml"],
      },
      outerEnv: { MSYS2_ARG_CONV_EXCL: "--manifest-path=" },
      expectedStaticPath: "C:\\alias",
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "inline MSYS2_ARG_CONV_EXCL=--manifest-path= does not match separate --manifest-path /c/alias operand (68 B refusal)",
      stage: {
        name: "focused",
        command: "bash.exe",
        args: ["-c", "MSYS2_ARG_CONV_EXCL=--manifest-path= exec scripts/test-rust.sh --manifest-path /c/alias/Cargo.toml"],
      },
      outerEnv: {},
      expectedStaticPath: "C:\\alias",
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "outer MSYS2_ARG_CONV_EXCL=--manifest-path= does not match separate --manifest-path /c/alias operand (68 B refusal)",
      stage: {
        name: "focused",
        command: "bash.exe",
        args: ["-c", "exec scripts/test-rust.sh --manifest-path /c/alias/Cargo.toml"],
      },
      outerEnv: { MSYS2_ARG_CONV_EXCL: "--manifest-path=" },
      expectedStaticPath: "C:\\alias",
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "bare test-rust.sh with inline MSYS2_ARG_CONV_EXCL=--manifest-path= defers unknown base to runtime runInTestTemp",
      stage: {
        name: "focused",
        command: "bash.exe",
        args: ["-c", "MSYS2_ARG_CONV_EXCL=--manifest-path= exec test-rust.sh --manifest-path=/c/alias/Cargo.toml"],
      },
      outerEnv: {},
      expectedRootCount: 0,
      expectPass: true,
    },
    {
      label: "bare test-rust.sh with outer MSYS2_ARG_CONV_EXCL=--manifest-path= defers unknown base to runtime runInTestTemp",
      stage: {
        name: "focused",
        command: "bash.exe",
        args: ["-c", "exec test-rust.sh --manifest-path=/c/alias/Cargo.toml"],
      },
      outerEnv: { MSYS2_ARG_CONV_EXCL: "--manifest-path=" },
      expectedStaticPath: "C:\\alias",
      expectBarePathLookup: true,
      expectPass: true,
    },
    {
      label: "bare test-rust.sh without matching exclusion refuses converted C:\\alias (68 B)",
      stage: {
        name: "focused",
        command: "bash.exe",
        args: ["-c", "exec test-rust.sh --manifest-path /c/alias/Cargo.toml"],
      },
      outerEnv: { MSYS2_ARG_CONV_EXCL: "--manifest-path=" },
      expectedStaticPath: "C:\\alias",
      expectBarePathLookup: true,
      expectedError: overAliasBudgetPattern,
    },
  ];
  for (const testCase of wrapperMsysCases) {
    const plan = windowsFixtureBudgetPlan({
      root: exactWinRoot,
      stages: [testCase.stage],
    }, "win32");
    assert.equal(plan.mode, "wrapper", testCase.label);
    if (testCase.expectedRootCount !== undefined) {
      assert.equal(plan.repositoryRoots.length, testCase.expectedRootCount, testCase.label);
    } else {
      assert.equal(plan.repositoryRoots.length, 1, testCase.label);
      assert.equal(plan.repositoryRoots[0].path, testCase.expectedStaticPath, testCase.label);
      if (testCase.expectBarePathLookup) {
        assert.equal(plan.repositoryRoots[0].barePathLookup, true, testCase.label);
      }
    }
    const callPrepare = () => prepareLauncherTestTemp({
      root: exactWinRoot,
      repositoryRoots: plan.repositoryRoots,
      wrapperInteropRoots: plan.wrapperInteropRoots,
      env: { TERMAL_TEST_USER_TEMP: winShortUserTemp ?? userTemp, ...testCase.outerEnv },
      platform: "win32",
      enforceWindowsFixtureBudget: plan.mode,
      fsOps: winFsOps,
    });
    if (testCase.expectPass) {
      const prepared = callPrepare();
      cleanupLauncherTestTemp(prepared, { removeRunRoot: true });
    } else {
      assert.throws(callPrepare, testCase.expectedError, testCase.label);
    }
  }

  // Deduplication must keep known-wrapper and bare-wrapper targets distinct even
  // when both statically normalize to `C:\alias`, and earlier `env -C` failures
  // must survive MSYS exclusion on both forms.
  const combinedWrapperPlan = windowsFixtureBudgetPlan({
    root: exactWinRoot,
    stages: [
      { name: "known", command: "bash.exe", args: ["-c", "exec scripts/test-rust.sh --manifest-path=/c/alias/Cargo.toml"] },
      { name: "bare", command: "bash.exe", args: ["-c", "exec test-rust.sh --manifest-path=/c/alias/Cargo.toml"] },
    ],
  }, "win32");
  assert.equal(combinedWrapperPlan.repositoryRoots.length, 2, "known and bare wrapper targets must not deduplicate");
  assert.equal(Boolean(combinedWrapperPlan.repositoryRoots[0].barePathLookup), false);
  assert.equal(combinedWrapperPlan.repositoryRoots[1].barePathLookup, true);

  for (const [label, args, outerEnv, expectedPattern] of [
    [
      "known wrapper preserves env -C D:missing drive-relative refusal under outer exclusion",
      ["-C", "D:missing", "bash.exe", "-c", "exec scripts/test-rust.sh --manifest-path=/c/alias/Cargo.toml"],
      { MSYS2_ARG_CONV_EXCL: "--manifest-path=" },
      /cannot resolve drive-relative Windows checkout target D:missing/u,
    ],
    [
      "bare wrapper preserves env -C D:missing drive-relative refusal under inline exclusion",
      ["-C", "D:missing", "bash.exe", "-c", "MSYS2_ARG_CONV_EXCL=--manifest-path= exec test-rust.sh --manifest-path=/c/alias/Cargo.toml"],
      {},
      /cannot resolve drive-relative Windows checkout target D:missing/u,
    ],
    [
      "bare wrapper preserves env -C /c/missing refusal under inline exclusion",
      ["-C", "/c/missing", "bash.exe", "-c", "MSYS2_ARG_CONV_EXCL=--manifest-path= exec test-rust.sh --manifest-path=/c/alias/Cargo.toml"],
      {},
      /cannot resolve Windows checkout target C:\\missing from env -C/u,
    ],
    [
      "bare wrapper preserves env -C /c/missing refusal under outer exclusion",
      ["-C", "/c/missing", "bash.exe", "-c", "exec test-rust.sh --manifest-path=/c/alias/Cargo.toml"],
      { MSYS2_ARG_CONV_EXCL: "--manifest-path=" },
      /cannot resolve Windows checkout target C:\\missing from env -C/u,
    ],
  ]) {
    const envPlan = windowsFixtureBudgetPlan({
      root: exactWinRoot,
      stages: [{ name: "focused", command: "env.exe", args }],
    }, "win32");
    assert.throws(
      () => prepareLauncherTestTemp({
        root: exactWinRoot,
        repositoryRoots: envPlan.repositoryRoots,
        wrapperInteropRoots: envPlan.wrapperInteropRoots,
        env: { TERMAL_TEST_USER_TEMP: winShortUserTemp ?? userTemp, ...outerEnv },
        platform: "win32",
        enforceWindowsFixtureBudget: envPlan.mode,
        fsOps: winFsOps,
      }),
      expectedPattern,
      label,
    );
  }

  // Recognized MSYS-mediated Cargo stages on native Windows (direct Cargo via
  // `env` or `sh`/`bash -c`, and `test-rust.sh` wrappers) must not guess where
  // non-drive MSYS POSIX mounts such as `/tmp/...` resolve when MSYS argument
  // conversion is active. Planning defers refusal until the effective stage
  // environment is known, matches `MSYS2_ARG_CONV_EXCL` against the full raw
  // token, refuses non-excluded mount operands before Cargo starts with a
  // Windows/MSYS-drive remedy, and applies ordinary Win32 67/68 budget checks
  // when excluded or on ordinary native Windows argv.
  const nonDriveMsysCases = [
    {
      label: "bash -c direct Cargo refuses non-drive /tmp manifest when unconverted",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "exec -- cargo.exe test --manifest-path /tmp/missing-checkout/Cargo.toml"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: true,
      expectedError: /cannot resolve Windows checkout target \/tmp\/missing-checkout\/Cargo\.toml from Cargo --manifest-path under MSYS.*C:\\\.\.\..*\/c\/\.\.\./u,
    },
    {
      label: "outer MSYS2_ARG_CONV_EXCL=/tmp/ excludes separate /tmp manifest and enforces 68 B budget",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "exec -- cargo.exe test --manifest-path /tmp/over-checkout/Cargo.toml"] },
      outerEnv: { MSYS2_ARG_CONV_EXCL: "/tmp/" },
      expectedMode: "direct-win32",
      expectMsysSteps: true,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "outer MSYS2_ARG_CONV_EXCL=/tmp/ excludes separate /tmp manifest and allows 67 B checkout",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "exec -- cargo.exe test --manifest-path /tmp/exact-checkout/Cargo.toml"] },
      outerEnv: { MSYS2_ARG_CONV_EXCL: "/tmp/" },
      expectedMode: "direct-win32",
      expectMsysSteps: true,
      expectPass: true,
    },
    {
      label: "outer MSYS2_ARG_CONV_EXCL=/tmp/ does not match attached --manifest-path=/tmp/... token",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "exec -- cargo.exe test --manifest-path=/tmp/over-checkout/Cargo.toml"] },
      outerEnv: { MSYS2_ARG_CONV_EXCL: "/tmp/" },
      expectedMode: "direct-win32",
      expectMsysSteps: true,
      expectedError: /cannot resolve Windows checkout target \/tmp\/over-checkout\/Cargo\.toml \(token --manifest-path=\/tmp\/over-checkout\/Cargo\.toml\) from Cargo --manifest-path under MSYS/u,
    },
    {
      label: "outer MSYS2_ARG_CONV_EXCL=--manifest-path= excludes attached --manifest-path=/tmp/... and enforces 68 B budget",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "exec -- cargo.exe test --manifest-path=/tmp/over-checkout/Cargo.toml"] },
      outerEnv: { MSYS2_ARG_CONV_EXCL: "--manifest-path=" },
      expectedMode: "direct-win32",
      expectMsysSteps: true,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "inline MSYS2_ARG_CONV_EXCL=--manifest-path= excludes attached --manifest-path=/tmp/... (67 B pass)",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "MSYS2_ARG_CONV_EXCL=--manifest-path= exec -- cargo.exe test --manifest-path=/tmp/exact-checkout/Cargo.toml"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectPass: true,
    },
    {
      label: "Bash exec -c clears inline and outer MSYS2_ARG_CONV_EXCL so /tmp manifest is refused",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "MSYS2_ARG_CONV_EXCL=/tmp/ exec -c -- cargo.exe test --manifest-path /tmp/exact-checkout/Cargo.toml"] },
      outerEnv: { MSYS2_ARG_CONV_EXCL: "*" },
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectedError: /cannot resolve Windows checkout target \/tmp\/exact-checkout\/Cargo\.toml from Cargo --manifest-path under MSYS/u,
    },
    {
      label: "inner env after exec -c restores MSYS2_ARG_CONV_EXCL=/tmp/ and enforces 68 B budget",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "exec -c -- env MSYS2_ARG_CONV_EXCL=/tmp/ cargo.exe test --manifest-path /tmp/over-checkout/Cargo.toml"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "env -u MSYS2_ARG_CONV_EXCL refuses direct Cargo -C /tmp/... even with outer exclusion",
      stage: { name: "focused", command: "env.exe", args: ["-u", "MSYS2_ARG_CONV_EXCL", "cargo.exe", "-C", "/tmp/exact-checkout", "test"] },
      outerEnv: { MSYS2_ARG_CONV_EXCL: "/tmp/" },
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectedError: /cannot resolve Windows checkout target \/tmp\/exact-checkout from Cargo -C under MSYS/u,
    },
    {
      label: "env direct Cargo attached -C/tmp/... ignores /tmp/ prefix and refuses with raw token",
      stage: { name: "focused", command: "env.exe", args: ["cargo.exe", "-C/tmp/over-checkout", "test"] },
      outerEnv: { MSYS2_ARG_CONV_EXCL: "/tmp/" },
      expectedMode: "direct-win32",
      expectMsysSteps: true,
      expectedError: /cannot resolve Windows checkout target \/tmp\/over-checkout \(token -C\/tmp\/over-checkout\) from Cargo -C under MSYS/u,
    },
    {
      label: "env direct Cargo attached -C/tmp/... honors -C exclusion and enforces 68 B budget",
      stage: { name: "focused", command: "env.exe", args: ["cargo.exe", "-C/tmp/over-checkout", "test"] },
      outerEnv: { MSYS2_ARG_CONV_EXCL: "-C" },
      expectedMode: "direct-win32",
      expectMsysSteps: true,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "wrapper scripts/test-rust.sh refuses non-drive /tmp manifest without exclusion",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "exec scripts/test-rust.sh --manifest-path /tmp/missing-checkout/Cargo.toml"] },
      outerEnv: {},
      expectedMode: "wrapper",
      expectMsysSteps: true,
      expectedError: /cannot resolve Windows checkout target \/tmp\/missing-checkout\/Cargo\.toml from Cargo --manifest-path under MSYS/u,
    },
    {
      label: "wrapper scripts/test-rust.sh with outer MSYS2_ARG_CONV_EXCL=/tmp/ enforces 68 B budget",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "exec scripts/test-rust.sh --manifest-path /tmp/over-checkout/Cargo.toml"] },
      outerEnv: { MSYS2_ARG_CONV_EXCL: "/tmp/" },
      expectedMode: "wrapper",
      expectMsysSteps: true,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "wrapper scripts/test-rust.sh with env -i refuses /tmp manifest despite outer exclusion",
      stage: { name: "focused", command: "env.exe", args: ["-i", "bash.exe", "-c", "exec scripts/test-rust.sh --manifest-path /tmp/exact-checkout/Cargo.toml"] },
      outerEnv: { MSYS2_ARG_CONV_EXCL: "*" },
      expectedMode: "wrapper",
      expectMsysSteps: false,
      expectedError: /cannot resolve Windows checkout target \/tmp\/exact-checkout\/Cargo\.toml from Cargo --manifest-path under MSYS/u,
    },
    {
      label: "bare test-rust.sh refuses non-drive /tmp manifest without exclusion",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "exec test-rust.sh --manifest-path /tmp/missing-checkout/Cargo.toml"] },
      outerEnv: {},
      expectedMode: "wrapper",
      expectMsysSteps: true,
      expectedError: /cannot resolve Windows checkout target \/tmp\/missing-checkout\/Cargo\.toml from Cargo --manifest-path under MSYS/u,
    },
    {
      label: "bare test-rust.sh with outer MSYS2_ARG_CONV_EXCL=/tmp/ defers unknown base to runtime runInTestTemp",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "exec test-rust.sh --manifest-path /tmp/over-checkout/Cargo.toml"] },
      outerEnv: { MSYS2_ARG_CONV_EXCL: "/tmp/" },
      expectedMode: "wrapper",
      expectMsysSteps: true,
      expectPass: true,
    },
    {
      label: "ordinary native Windows cargo.exe argv resolves /tmp directly without MSYS refusal (67 B pass)",
      stage: { name: "focused", command: "cargo.exe", args: ["test", "--manifest-path", "/tmp/exact-checkout/Cargo.toml"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectPass: true,
    },
    {
      label: "ordinary native Windows cargo.exe argv resolves /tmp directly and enforces 68 B budget",
      stage: { name: "focused", command: "cargo.exe", args: ["test", "--manifest-path", "/tmp/over-checkout/Cargo.toml"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "bash -c direct Cargo --no-run preserves skip even with /tmp manifest",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "exec -- cargo.exe test --no-run --manifest-path /tmp/missing-checkout/Cargo.toml"] },
      outerEnv: {},
      expectedMode: false,
      expectedRootCount: 0,
      expectPass: true,
    },
    {
      label: "bash -c direct Cargo --help preserves skip even with /tmp manifest",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "exec -- cargo.exe test --help --manifest-path /tmp/missing-checkout/Cargo.toml"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectedRootCount: 0,
      expectPass: true,
    },
    {
      label: "unquoted leading MSYS2_ARG_CONV_EXCL=* refuses 68 B checkout before Cargo starts",
      root: overWinRoot,
      stage: { name: "focused", command: "bash.exe", args: ["-c", "MSYS2_ARG_CONV_EXCL=* exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "unquoted leading MSYS2_ARG_CONV_EXCL=* allows 67 B checkout",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "MSYS2_ARG_CONV_EXCL=* exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectPass: true,
    },
    {
      label: "unquoted leading MSYS2_ARG_CONV_EXCL=* excludes /tmp manifest and enforces 68 B budget",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "MSYS2_ARG_CONV_EXCL=* exec -- cargo.exe test --manifest-path /tmp/over-checkout/Cargo.toml"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "unquoted leading MSYS2_ARG_CONV_EXCL=* excludes /tmp manifest and allows 67 B checkout",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "MSYS2_ARG_CONV_EXCL=* exec -- cargo.exe test --manifest-path /tmp/exact-checkout/Cargo.toml"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectPass: true,
    },
    {
      label: "consecutive leading assignments with literal ?, [a], and * preserve exclusion and enforce 68 B budget",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "FOO=a?b[a] MSYS2_ARG_CONV_EXCL=\"\"* exec -- cargo.exe test --manifest-path=/tmp/over-checkout/Cargo.toml"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "unquoted leading MSYS2_ARG_CONV_EXCL=* before exec -c is cleared and refuses /tmp manifest",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "MSYS2_ARG_CONV_EXCL=* exec -c -- cargo.exe test --manifest-path /tmp/exact-checkout/Cargo.toml"] },
      outerEnv: { MSYS2_ARG_CONV_EXCL: "*" },
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectedError: /cannot resolve Windows checkout target \/tmp\/exact-checkout\/Cargo\.toml from Cargo --manifest-path under MSYS/u,
    },
    {
      label: "globbed command argument after env stays unrecognized",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "env MSYS2_ARG_CONV_EXCL=* cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: false,
      expectedRootCount: 0,
      expectPass: true,
    },
    {
      label: "globbed command argument after exec stays unrecognized",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "exec MSYS2_ARG_CONV_EXCL=* cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: false,
      expectedRootCount: 0,
      expectPass: true,
    },
    {
      label: "globbed Cargo argument stays unrecognized",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "cargo.exe test foo*"] },
      outerEnv: {},
      expectedMode: false,
      expectedRootCount: 0,
      expectPass: true,
    },
    {
      label: "double-quoted assignment name with glob stays unrecognized",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "\"MSYS2_ARG_CONV_EXCL\"=* cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: false,
      expectedRootCount: 0,
      expectPass: true,
    },
    {
      label: "single-quoted assignment name with glob stays unrecognized",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "'MSYS2_ARG_CONV_EXCL'=* cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: false,
      expectedRootCount: 0,
      expectPass: true,
    },
    {
      label: "escaped equals before glob stays unrecognized",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "MSYS2_ARG_CONV_EXCL\\=* cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: false,
      expectedRootCount: 0,
      expectPass: true,
    },
    {
      label: "quoted equals before glob stays unrecognized",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "MSYS2_ARG_CONV_EXCL'='* cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: false,
      expectedRootCount: 0,
      expectPass: true,
    },
    {
      label: "leading assignment with unquoted tilde at value start stays unrecognized",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "FOO=~ cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: false,
      expectedRootCount: 0,
      expectPass: true,
    },
    {
      label: "leading assignment with unquoted tilde after colon stays unrecognized",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "FOO=a:~ cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: false,
      expectedRootCount: 0,
      expectPass: true,
    },
    {
      label: "leading assignment with line-continuation before tilde stays unrecognized",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "FOO=\\\n~ cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: false,
      expectedRootCount: 0,
      expectPass: true,
    },
    {
      label: "tilde after second equals in leading assignment stays literal and refuses 68 B checkout",
      root: overWinRoot,
      stage: { name: "focused", command: "bash.exe", args: ["-c", "FOO=mode=~ MSYS2_ARG_CONV_EXCL=* exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "tilde after empty quotes or quoted/escaped colon in leading assignment stays literal (67 B pass)",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "FOO=\"\"~ BAR=a':'~ BAZ=a\\:~ MSYS2_ARG_CONV_EXCL=* exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectPass: true,
    },
    {
      label: "bash --noprofile --norc -c refuses 68 B checkout before Cargo starts",
      root: overWinRoot,
      stage: { name: "focused", command: "bash.exe", args: ["--noprofile", "--norc", "-c", "exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "bash --noprofile --norc -c allows 67 B checkout",
      stage: { name: "focused", command: "bash.exe", args: ["--noprofile", "--norc", "-c", "exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectPass: true,
    },
    {
      label: "bash --noprofile --norc -in -c stays syntax-only on 68 B checkout (startup -n suppresses execution)",
      root: overWinRoot,
      stage: { name: "focused", command: "bash.exe", args: ["--noprofile", "--norc", "-in", "-c", "exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: false,
      expectedRootCount: 0,
      expectPass: true,
    },
    {
      label: "bash --noprofile --norc -i -c executes Cargo and refuses 68 B checkout before start",
      root: overWinRoot,
      stage: { name: "focused", command: "bash.exe", args: ["--noprofile", "--norc", "-i", "-c", "exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "bash --noprofile --norc -in -c +n clears noexec after -c and refuses 68 B checkout",
      root: overWinRoot,
      stage: { name: "focused", command: "bash.exe", args: ["--noprofile", "--norc", "-in", "-c", "+n", "exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "bash --noprofile --norc -in -c +o noexec clears noexec after -c and refuses 68 B checkout",
      root: overWinRoot,
      stage: { name: "focused", command: "bash.exe", args: ["--noprofile", "--norc", "-in", "-c", "+o", "noexec", "exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "bash --noprofile --norc -in -c +eo noexec clears noexec in grouped flag and refuses 68 B checkout",
      root: overWinRoot,
      stage: { name: "focused", command: "bash.exe", args: ["--noprofile", "--norc", "-in", "-c", "+eo", "noexec", "exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "bash --noprofile --norc -c -e executes Cargo and refuses 68 B checkout",
      root: overWinRoot,
      stage: { name: "focused", command: "bash.exe", args: ["--noprofile", "--norc", "-c", "-e", "exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "bash --noprofile --norc -c -n enables noexec after -c and stays syntax-only on 68 B checkout",
      root: overWinRoot,
      stage: { name: "focused", command: "bash.exe", args: ["--noprofile", "--norc", "-c", "-n", "exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: false,
      expectedRootCount: 0,
      expectPass: true,
    },
    {
      label: "bash --noprofile --norc -n -c COMMAND +n does not treat post-command +n as shell option",
      root: overWinRoot,
      stage: { name: "focused", command: "bash.exe", args: ["--noprofile", "--norc", "-n", "-c", "exec -- cargo.exe test --bin termal", "+n"] },
      outerEnv: {},
      expectedMode: false,
      expectedRootCount: 0,
      expectPass: true,
    },
    {
      label: "bash -in -c +n -- preserves $0, $@, and inner -- after clearing noexec (68 B refusal)",
      stage: {
        name: "focused",
        command: "bash.exe",
        args: [
          "--noprofile",
          "--norc",
          "-in",
          "-c",
          "+n",
          "--",
          "exec -- cargo.exe test \"$@\"",
          "_",
          "--manifest-path",
          "/tmp/over-checkout/Cargo.toml",
        ],
      },
      outerEnv: { MSYS2_ARG_CONV_EXCL: "/tmp/" },
      expectedMode: "direct-win32",
      expectMsysSteps: true,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "bash -in -c +n - ends options on single dash and refuses 68 B checkout",
      root: overWinRoot,
      stage: { name: "focused", command: "bash.exe", args: ["--noprofile", "--norc", "-in", "-c", "+n", "-", "exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "bash --noprofile --norc -o physical -c refuses 68 B checkout before Cargo starts",
      root: overWinRoot,
      stage: { name: "focused", command: "bash.exe", args: ["--noprofile", "--norc", "-o", "physical", "-c", "exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "bash --noprofile --norc -o physical -c passes 67 B checkout",
      root: exactWinRoot,
      stage: { name: "focused", command: "bash.exe", args: ["--noprofile", "--norc", "-o", "physical", "-c", "exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectPass: true,
    },
    {
      label: "bash --noprofile --norc -co physical refuses 68 B checkout before Cargo starts",
      root: overWinRoot,
      stage: { name: "focused", command: "bash.exe", args: ["--noprofile", "--norc", "-co", "physical", "exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "bash --noprofile --norc -P -c refuses 68 B checkout before Cargo starts",
      root: overWinRoot,
      stage: { name: "focused", command: "bash.exe", args: ["--noprofile", "--norc", "-P", "-c", "exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "Git sh.exe --noprofile --norc -c -P refuses 68 B checkout before Cargo starts",
      root: overWinRoot,
      stage: { name: "focused", command: "sh.exe", args: ["--noprofile", "--norc", "-c", "-P", "exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "bash --noprofile --norc -nP -c stays syntax-only on 68 B checkout",
      root: overWinRoot,
      stage: { name: "focused", command: "bash.exe", args: ["--noprofile", "--norc", "-nP", "-c", "exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: false,
      expectedRootCount: 0,
      expectPass: true,
    },
    {
      label: "nested bash under -o physical -c preserves direct Cargo refusal on 68 B checkout",
      root: overWinRoot,
      stage: {
        name: "focused",
        command: "bash.exe",
        args: ["--noprofile", "--norc", "-o", "physical", "-c", "bash.exe --noprofile --norc -c 'exec -- cargo.exe test --bin termal'"],
      },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "bash -c --norc keeps long startup option rejected after short option",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "--norc", "exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: false,
      expectedRootCount: 0,
      expectPass: true,
    },
    {
      label: "bash --noprofile --norc --login --posix -c -- preserves $0, $@, and inner -- (68 B refusal)",
      stage: {
        name: "focused",
        command: "bash.exe",
        args: [
          "--noprofile",
          "--norc",
          "--login",
          "--posix",
          "-c",
          "--",
          "exec -- cargo.exe test \"$@\"",
          "_",
          "--manifest-path",
          "/tmp/over-checkout/Cargo.toml",
        ],
      },
      outerEnv: { MSYS2_ARG_CONV_EXCL: "/tmp/" },
      expectedMode: "direct-win32",
      expectMsysSteps: true,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "bash --noprofile --norc -c -- preserves $0, $@, and inner -- (67 B pass)",
      stage: {
        name: "focused",
        command: "bash.exe",
        args: [
          "--noprofile",
          "--norc",
          "-c",
          "--",
          "exec -- cargo.exe test \"$@\"",
          "_",
          "--manifest-path",
          "/tmp/exact-checkout/Cargo.toml",
        ],
      },
      outerEnv: { MSYS2_ARG_CONV_EXCL: "/tmp/" },
      expectedMode: "direct-win32",
      expectMsysSteps: true,
      expectPass: true,
    },
    {
      label: "Git for Windows sh.exe --noprofile --norc -c -- refuses 68 B checkout",
      root: overWinRoot,
      stage: { name: "focused", command: "sh.exe", args: ["--noprofile", "--norc", "-c", "--", "exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: "direct-win32",
      expectMsysSteps: false,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "bash --noprofile --norc scripts/test-rust.sh wrapper refuses 68 B checkout",
      root: overWinRoot,
      stage: { name: "focused", command: "bash.exe", args: ["--noprofile", "--norc", "scripts/test-rust.sh"] },
      outerEnv: {},
      expectedMode: "wrapper",
      expectMsysSteps: false,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "bash --noprofile --norc -c -- wrapper preserves $0 and $@ (68 B refusal)",
      stage: {
        name: "focused",
        command: "bash.exe",
        args: [
          "--noprofile",
          "--norc",
          "-c",
          "--",
          "exec scripts/test-rust.sh \"$@\"",
          "_",
          "--manifest-path",
          "/tmp/over-checkout/Cargo.toml",
        ],
      },
      outerEnv: { MSYS2_ARG_CONV_EXCL: "/tmp/" },
      expectedMode: "wrapper",
      expectMsysSteps: true,
      expectedError: overAliasBudgetPattern,
    },
    {
      label: "bash long startup option after short option (-e --norc) stays unrecognized",
      stage: { name: "focused", command: "bash.exe", args: ["-e", "--norc", "-c", "exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: false,
      expectedRootCount: 0,
      expectPass: true,
    },
    {
      label: "bash --rcfile stays unrecognized",
      stage: { name: "focused", command: "bash.exe", args: ["--rcfile", "/tmp/rc", "-c", "exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: false,
      expectedRootCount: 0,
      expectPass: true,
    },
    {
      label: "bash --init-file stays unrecognized",
      stage: { name: "focused", command: "bash.exe", args: ["--init-file", "/tmp/rc", "-c", "exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: false,
      expectedRootCount: 0,
      expectPass: true,
    },
    {
      label: "bash -c with double -- separator treats second -- as command string",
      stage: { name: "focused", command: "bash.exe", args: ["-c", "--", "--", "exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: false,
      expectedRootCount: 0,
      expectPass: true,
    },
    {
      label: "bash --noprofile -- before -c treats -c as script operand",
      stage: { name: "focused", command: "bash.exe", args: ["--noprofile", "--", "-c", "exec -- cargo.exe test --bin termal"] },
      outerEnv: {},
      expectedMode: false,
      expectedRootCount: 0,
      expectPass: true,
    },
    {
      label: "bash --noprofile --norc -c with opaque text naming test-rust.sh is not misclassified as wrapper",
      stage: { name: "focused", command: "bash.exe", args: ["--noprofile", "--norc", "-c", "echo test-rust.sh"] },
      outerEnv: {},
      expectedMode: false,
      expectedRootCount: 0,
      expectPass: true,
    },
  ];
  for (const testCase of nonDriveMsysCases) {
    const caseRoot = testCase.root ?? exactWinRoot;
    const plan = windowsFixtureBudgetPlan({
      root: caseRoot,
      stages: [testCase.stage],
    }, "win32");
    assert.equal(plan.mode, testCase.expectedMode, testCase.label);
    if (testCase.expectedRootCount !== undefined) {
      assert.equal(plan.repositoryRoots.length, testCase.expectedRootCount, testCase.label);
    } else {
      assert.equal(plan.repositoryRoots.length, 1, testCase.label);
      assert.equal(
        Array.isArray(plan.repositoryRoots[0].msysCargoSteps),
        testCase.expectMsysSteps,
        testCase.label,
      );
    }
    const callPrepare = () => prepareLauncherTestTemp({
      root: caseRoot,
      repositoryRoots: plan.repositoryRoots,
      wrapperInteropRoots: plan.wrapperInteropRoots,
      directTempStages: plan.directTempStages,
      env: { TERMAL_TEST_USER_TEMP: winShortUserTemp ?? userTemp, ...testCase.outerEnv },
      platform: "win32",
      enforceWindowsFixtureBudget: plan.mode,
      fsOps: winFsOps,
    });
    if (testCase.expectPass) {
      const prepared = callPrepare();
      cleanupLauncherTestTemp(prepared, { removeRunRoot: true });
    } else {
      assert.throws(callPrepare, testCase.expectedError, testCase.label);
    }
  }

  // Deduplication must keep separate and attached MSYS operands distinct even
  // when both normalize to the same fallback Win32 path, because outer
  // `MSYS2_ARG_CONV_EXCL=/tmp/` excludes only the separate token.
  const separateVsAttachedPlan = windowsFixtureBudgetPlan({
    root: exactWinRoot,
    stages: [
      { name: "separate", command: "bash.exe", args: ["-c", "exec -- cargo.exe test --manifest-path /tmp/exact-checkout/Cargo.toml"] },
      { name: "attached", command: "bash.exe", args: ["-c", "exec -- cargo.exe test --manifest-path=/tmp/exact-checkout/Cargo.toml"] },
    ],
  }, "win32");
  assert.equal(
    separateVsAttachedPlan.repositoryRoots.length,
    2,
    "separate and attached /tmp manifest tokens must not deduplicate",
  );
  assert.throws(
    () => prepareLauncherTestTemp({
      root: exactWinRoot,
      repositoryRoots: separateVsAttachedPlan.repositoryRoots,
      directTempStages: separateVsAttachedPlan.directTempStages,
      env: { TERMAL_TEST_USER_TEMP: winShortUserTemp ?? userTemp, MSYS2_ARG_CONV_EXCL: "/tmp/" },
      platform: "win32",
      enforceWindowsFixtureBudget: separateVsAttachedPlan.mode,
      fsOps: winFsOps,
    }),
    /cannot resolve Windows checkout target \/tmp\/exact-checkout\/Cargo\.toml \(token --manifest-path=\/tmp\/exact-checkout\/Cargo\.toml\) from Cargo --manifest-path under MSYS/u,
    "attached /tmp manifest must still be refused when combined with an excluded separate /tmp manifest",
  );

  // Under Linux/WSL, Bash long startup flags (`--noprofile`, `--norc`,
  // `--login`, `--posix`) and `-c --` are recognized for `bash`, whereas plain
  // POSIX `sh` rejects Bash long startup flags without host probing.
  const wslBashStartupPlan = windowsFixtureBudgetPlan({
    root: "/mnt/c/work",
    stages: [{
      name: "focused",
      command: "bash",
      args: ["--noprofile", "--norc", "-c", "--", "exec -- cargo.exe test --bin termal"],
    }],
  }, "linux");
  assert.equal(wslBashStartupPlan.mode, "direct-win32");
  assert.equal(wslBashStartupPlan.repositoryRoots.length, 1);
  const wslPosixShLongFlagPlan = windowsFixtureBudgetPlan({
    root: "/mnt/c/work",
    stages: [{
      name: "focused",
      command: "sh",
      args: ["--norc", "-c", "exec cargo.exe test --bin termal"],
    }],
  }, "linux");
  assert.equal(wslPosixShLongFlagPlan.mode, false);
  assert.deepEqual(wslPosixShLongFlagPlan.repositoryRoots, []);
  const wslPosixShClearNoExecPlan = windowsFixtureBudgetPlan({
    root: "/mnt/c/work",
    stages: [{
      name: "focused",
      command: "sh",
      args: ["-n", "-c", "+n", "exec cargo.exe test --bin termal"],
    }],
  }, "linux");
  assert.equal(wslPosixShClearNoExecPlan.mode, "direct-win32");
  assert.equal(wslPosixShClearNoExecPlan.repositoryRoots.length, 1);
  const wslPosixShExecDashDashPlan = windowsFixtureBudgetPlan({
    root: "/mnt/c/work",
    stages: [{
      name: "focused",
      command: "sh",
      args: ["-n", "-c", "+n", "exec -- cargo.exe test --bin termal"],
    }],
  }, "linux");
  assert.equal(wslPosixShExecDashDashPlan.mode, false);
  assert.deepEqual(wslPosixShExecDashDashPlan.repositoryRoots, []);
  const wslPosixShShortPhysicalPlan = windowsFixtureBudgetPlan({
    root: "/mnt/c/work",
    stages: [{
      name: "focused",
      command: "sh",
      args: ["-P", "-c", "exec cargo.exe test --bin termal"],
    }],
  }, "linux");
  assert.equal(wslPosixShShortPhysicalPlan.mode, false);
  assert.deepEqual(wslPosixShShortPhysicalPlan.repositoryRoots, []);

  // Bare script-file operands (`bash.exe test-rust.sh`) may resolve either in
  // the working directory or on `PATH`, so preflight treats the base checkout
  // as unknown (never computing `dirname(cwd)`) while preserving explicit
  // `./test-rust.sh`, `scripts/test-rust.sh`, and known absolute manifests.
  const bareScriptFilePlan = windowsFixtureBudgetPlan({
    root: `${overWinRoot}\\sub`,
    stages: [{ name: "focused", command: "bash.exe", args: ["test-rust.sh"] }],
  }, "win32");
  assert.equal(bareScriptFilePlan.mode, "wrapper");
  assert.deepEqual(bareScriptFilePlan.repositoryRoots, []);
  assert.equal(bareScriptFilePlan.wrapperInteropRoots.length, 1);
  assert.equal(bareScriptFilePlan.wrapperInteropRoots[0].barePathLookup, true);

  const localDotScriptPlan = windowsFixtureBudgetPlan({
    root: `${overWinRoot}\\sub`,
    stages: [{ name: "focused", command: "bash.exe", args: ["./test-rust.sh"] }],
  }, "win32");
  assert.equal(localDotScriptPlan.mode, "wrapper");
  assert.equal(localDotScriptPlan.repositoryRoots.length, 1);
  assert.equal(localDotScriptPlan.repositoryRoots[0].path, overWinRoot);
  assert.equal(Boolean(localDotScriptPlan.repositoryRoots[0].barePathLookup), false);
  assert.equal(Boolean(localDotScriptPlan.wrapperInteropRoots[0].barePathLookup), false);

  const relativeScriptsPlan = windowsFixtureBudgetPlan({
    root: overWinRoot,
    stages: [{ name: "focused", command: "bash.exe", args: ["scripts/test-rust.sh"] }],
  }, "win32");
  assert.equal(relativeScriptsPlan.mode, "wrapper");
  assert.equal(relativeScriptsPlan.repositoryRoots.length, 1);
  assert.equal(relativeScriptsPlan.repositoryRoots[0].path, overWinRoot);
  assert.equal(Boolean(relativeScriptsPlan.repositoryRoots[0].barePathLookup), false);

  const bareScriptManifestPlan = windowsFixtureBudgetPlan({
    root: exactWinRoot,
    stages: [{ name: "focused", command: "bash.exe", args: ["test-rust.sh", "--manifest-path", "C:\\alias\\Cargo.toml"] }],
  }, "win32");
  assert.equal(bareScriptManifestPlan.mode, "wrapper");
  assert.equal(bareScriptManifestPlan.repositoryRoots.length, 1);
  assert.equal(bareScriptManifestPlan.repositoryRoots[0].path, "C:\\alias");
  assert.equal(bareScriptManifestPlan.repositoryRoots[0].barePathLookup, true);
  assert.throws(
    () => prepareLauncherTestTemp({
      root: exactWinRoot,
      repositoryRoots: bareScriptManifestPlan.repositoryRoots,
      wrapperInteropRoots: bareScriptManifestPlan.wrapperInteropRoots,
      env: { TERMAL_TEST_USER_TEMP: winShortUserTemp ?? userTemp },
      platform: "win32",
      enforceWindowsFixtureBudget: bareScriptManifestPlan.mode,
      fsOps: winFsOps,
    }),
    overAliasBudgetPattern,
    "bare script operand with explicit over-budget absolute manifest must still refuse",
  );

  // Stage-local `TERMAL_TEST_USER_TEMP` overrides on Win32 wrappers are
  // budgeted against the wrapper's actual temp directory (without launcher
  // `explicitRunRoot`), while inheriting wrappers and direct Cargo stages
  // (including `cargo` without `.exe` and `cargo test --help`) still budget
  // the launcher's temp root.
  const overWinTempPattern = new RegExp(
    `Windows Rust fixture directory budget exceeded \\(\\d+ bytes > 67 bytes for ${overWinUserTempTestsRoot.replaceAll("\\", "\\\\")}\\\\run-XXXXXX\\)`,
    "u",
  );
  const borderlineWinTempPattern = new RegExp(
    `Windows Rust fixture directory budget exceeded \\(68 bytes > 67 bytes for ${borderlineWinTestsRoot.replaceAll("\\", "\\\\")}\\\\run-XXXXXX\\)`,
    "u",
  );
  const stageUserTempCases = [
    {
      label: "short stage TERMAL_TEST_USER_TEMP=C:/t passes even when launcher temp is over budget",
      stages: [{ name: "focused", command: "bash.exe", args: ["-c", "TERMAL_TEST_USER_TEMP=C:/t exec scripts/test-rust.sh --bin termal"] }],
      launcherTemp: overUserTemp,
      expectPass: true,
    },
    {
      label: "short stage TERMAL_TEST_USER_TEMP=C:/t ignores over-budget launcher explicitRunRoot",
      stages: [{ name: "focused", command: "bash.exe", args: ["-c", "TERMAL_TEST_USER_TEMP=C:/t exec scripts/test-rust.sh --bin termal"] }],
      launcherTemp: overUserTemp,
      explicitRunRoot: join(overUserTempTestsRoot, "run-explicit-override-ignored"),
      expectPass: true,
    },
    {
      label: "long stage TERMAL_TEST_USER_TEMP refuses citing the actual long override when launcher temp is short",
      stages: [{ name: "focused", command: "bash.exe", args: ["-c", `TERMAL_TEST_USER_TEMP=${overWinUserTempRoot.replaceAll("\\", "/")} exec scripts/test-rust.sh --bin termal`] }],
      launcherTemp: winShortUserTemp ?? userTemp,
      expectedError: overWinTempPattern,
    },
    {
      label: "inheriting wrapper still refuses on over-budget launcher temp",
      stages: [{ name: "focused", command: "bash.exe", args: ["-c", "exec scripts/test-rust.sh --bin termal"] }],
      launcherTemp: overUserTemp,
      expectedError: overWinTempPattern,
    },
    {
      label: "mixed plan (short wrapper override + inheriting wrapper) still refuses on over-budget launcher temp",
      stages: [
        { name: "short", command: "bash.exe", args: ["-c", "TERMAL_TEST_USER_TEMP=C:/t exec scripts/test-rust.sh --bin termal"] },
        { name: "inherit", command: "bash.exe", args: ["-c", "exec scripts/test-rust.sh --bin termal"] },
      ],
      launcherTemp: overUserTemp,
      expectedError: overWinTempPattern,
    },
    {
      label: "mixed plan (short wrapper override + direct cargo without .exe) still refuses on over-budget launcher temp",
      stages: [
        { name: "short", command: "bash.exe", args: ["-c", "TERMAL_TEST_USER_TEMP=C:/t exec scripts/test-rust.sh --bin termal"] },
        { name: "direct", command: "cargo", args: ["test", "--bin", "termal"] },
      ],
      launcherTemp: overUserTemp,
      expectedError: overWinTempPattern,
    },
    {
      label: "mixed plan (short wrapper override + direct cargo) uses direct explicitRunRoot budget instead of wrapper run-XXXXXX",
      stages: [
        { name: "short", command: "bash.exe", args: ["-c", "TERMAL_TEST_USER_TEMP=C:/t exec scripts/test-rust.sh --bin termal"] },
        { name: "direct", command: "cargo", args: ["test", "--bin", "termal"] },
      ],
      launcherTemp: borderlineUserTemp,
      explicitRunRoot: join(borderlineTestsRoot, "run-1"),
      expectPass: true,
    },
    {
      label: "mixed plan (inheriting wrapper + direct cargo) keeps wrapper run-XXXXXX budget even when explicitRunRoot is short",
      stages: [
        { name: "inherit", command: "bash.exe", args: ["-c", "exec scripts/test-rust.sh --bin termal"] },
        { name: "direct", command: "cargo", args: ["test", "--bin", "termal"] },
      ],
      launcherTemp: borderlineUserTemp,
      explicitRunRoot: join(borderlineTestsRoot, "run-1"),
      expectedError: borderlineWinTempPattern,
    },
    {
      label: "mixed plan (short wrapper override + direct cargo test --help without .exe) still refuses on over-budget launcher temp",
      stages: [
        { name: "short", command: "bash.exe", args: ["-c", "TERMAL_TEST_USER_TEMP=C:/t exec scripts/test-rust.sh --bin termal"] },
        { name: "direct-help", command: "cargo", args: ["test", "--help"] },
      ],
      launcherTemp: overUserTemp,
      expectedError: overWinTempPattern,
    },
    {
      label: "env -u TERMAL_TEST_USER_TEMP defers to actual wrapper instead of refusing on over-budget launcher temp",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_USER_TEMP", "bash.exe", "-c", "exec scripts/test-rust.sh --bin termal"] }],
      launcherTemp: overUserTemp,
      expectPass: true,
    },
    {
      label: "drive-relative /c/t stage override on Win32 defers to runtime wrapper without MSYS rewrite",
      stages: [{ name: "focused", command: "bash.exe", args: ["-c", "TERMAL_TEST_USER_TEMP=/c/t exec scripts/test-rust.sh --bin termal"] }],
      launcherTemp: overUserTemp,
      expectPass: true,
    },
    {
      label: "invalid forward-slash traversal in stage TERMAL_TEST_USER_TEMP is not swallowed",
      stages: [{ name: "focused", command: "bash.exe", args: ["-c", "TERMAL_TEST_USER_TEMP=C:/t/../bad exec scripts/test-rust.sh --bin termal"] }],
      launcherTemp: winShortUserTemp ?? userTemp,
      expectedError: /must not contain parent traversal/u,
    },
    {
      label: "invalid backslash traversal in stage TERMAL_TEST_USER_TEMP is not swallowed",
      stages: [{ name: "focused", command: "bash.exe", args: ["-c", "TERMAL_TEST_USER_TEMP='C:\\t\\..\\bad' exec scripts/test-rust.sh --bin termal"] }],
      launcherTemp: winShortUserTemp ?? userTemp,
      expectedError: /must not contain parent traversal/u,
    },
    {
      label: "forward-slash UNC wrapper TERMAL_TEST_USER_TEMP at exact 67 B (with run-XXXXXX suffix) passes and measures UNC",
      stages: [{ name: "focused", command: "bash.exe", args: ["-c", `TERMAL_TEST_USER_TEMP=${uncExactWrapperFwd} exec scripts/test-rust.sh --bin termal`] }],
      launcherTemp: overUserTemp,
      expectPass: true,
      expectUncProbe: uncExactWrapperWinRoot,
    },
    {
      label: "forward-slash UNC wrapper TERMAL_TEST_USER_TEMP at 68 B (with run-XXXXXX suffix) refuses before Cargo starts",
      stages: [{ name: "focused", command: "bash.exe", args: ["-c", `TERMAL_TEST_USER_TEMP=${uncOverWrapperFwd} exec scripts/test-rust.sh --bin termal`] }],
      launcherTemp: winShortUserTemp ?? userTemp,
      expectedError: new RegExp(
        `Windows Rust fixture directory budget exceeded \\(68 bytes > 67 bytes for ${uncOverWrapperWinRoot.replaceAll("\\", "\\\\")}\\\\termal\\\\tests\\\\run-XXXXXX\\)`,
        "u",
      ),
    },
    {
      label: "recognized wrapper invoked from nested directory without Cargo.toml walks upward to at-budget 67 B parent checkout",
      rootDir: exactWinRoot,
      stages: [{ name: "focused", command: "bash.exe", args: ["nested/scripts/test-rust.sh", "--bin", "termal"] }],
      launcherTemp: winShortUserTemp ?? userTemp,
      expectPass: true,
      expectRepoProbe: `${exactWinRoot}\\.tmp`,
      expectNoRepoProbe: `${exactNestedWinDir}\\.tmp`,
    },
    {
      label: "recognized wrapper invoked from nested directory without Cargo.toml walks upward and refuses 68 B parent checkout before Cargo starts",
      rootDir: overWinRoot,
      stages: [{ name: "focused", command: "bash.exe", args: ["nested/scripts/test-rust.sh", "--bin", "termal"] }],
      launcherTemp: winShortUserTemp ?? userTemp,
      expectedError: new RegExp(
        `Windows Rust fixture directory budget exceeded for repository-local fixtures \\(68 bytes > 67 bytes for ${overWinRoot.replaceAll("\\", "\\\\")}\\\\\\.tmp\\)`,
        "u",
      ),
      expectNoRepoProbe: `${overNestedWinDir}\\.tmp`,
    },
    {
      label: "script-file dispatcher forwarding scripts/test-rust.sh refuses over-budget Win32 wrapper temp before stage starts",
      rootDir: overWinRoot,
      stages: [{ name: "focused", command: "bash.exe", args: ["scripts/dispatch.sh", "scripts/test-rust.sh"] }],
      launcherTemp: overUserTemp,
      expectedError: overWinTempPattern,
    },
    {
      label: "script-file dispatcher forwarding scripts/test-rust.sh passes short Win32 temp without inferring checkout root",
      rootDir: overWinRoot,
      stages: [{ name: "focused", command: "bash.exe", args: ["scripts/dispatch.sh", "scripts/test-rust.sh"] }],
      launcherTemp: winShortUserTemp ?? userTemp,
      expectPass: true,
      expectNoRepoProbe: `${overWinRoot}\\.tmp`,
    },
  ];
  for (const testCase of stageUserTempCases) {
    observedSimulatedProbes.length = 0;
    const caseRoot = testCase.rootDir ?? exactWinRoot;
    const plan = windowsFixtureBudgetPlan({ root: caseRoot, stages: testCase.stages }, "win32");
    const callPrepare = () => prepareLauncherTestTemp({
      root: caseRoot,
      repositoryRoots: plan.repositoryRoots,
      wrapperInteropRoots: plan.wrapperInteropRoots,
      env: {
        TERMAL_TEST_USER_TEMP: testCase.launcherTemp,
        ...(testCase.explicitRunRoot ? { TERMAL_TEST_RUN_ROOT: testCase.explicitRunRoot } : {}),
      },
      platform: "win32",
      enforceWindowsFixtureBudget: plan.mode,
      hasDirectWin32: Boolean(plan.hasDirectWin32),
      fsOps: winFsOps,
    });
    if (testCase.expectPass) {
      const prepared = callPrepare();
      cleanupLauncherTestTemp(prepared, { removeRunRoot: true });
      if (testCase.expectUncProbe) {
        assert.ok(
          observedSimulatedProbes.some((entry) => entry.op === "lstatSync" && entry.path === testCase.expectUncProbe),
          `${testCase.label}: expected UNC probe ${testCase.expectUncProbe}, saw ${JSON.stringify(observedSimulatedProbes)}`,
        );
      }
      if (testCase.expectRepoProbe) {
        assert.ok(
          observedSimulatedProbes.some((entry) => entry.op === "lstatSync" && entry.path === testCase.expectRepoProbe),
          `${testCase.label}: expected parent repo .tmp probe ${testCase.expectRepoProbe}, saw ${JSON.stringify(observedSimulatedProbes)}`,
        );
      }
      if (testCase.expectNoRepoProbe) {
        assert.ok(
          !observedSimulatedProbes.some((entry) => entry.path === testCase.expectNoRepoProbe),
          `${testCase.label}: unexpected nested repo .tmp probe ${testCase.expectNoRepoProbe} in ${JSON.stringify(observedSimulatedProbes)}`,
        );
      }
    } else {
      assert.throws(callPrepare, testCase.expectedError, testCase.label);
      if (testCase.expectNoRepoProbe) {
        assert.ok(
          !observedSimulatedProbes.some((entry) => entry.path === testCase.expectNoRepoProbe),
          `${testCase.label}: unexpected nested repo .tmp probe ${testCase.expectNoRepoProbe} in ${JSON.stringify(observedSimulatedProbes)}`,
        );
      }
    }
  }

  // Recognized Win32 direct Cargo stages with `env.exe` overrides budget their
  // effective (TERMAL_TEST_USER_TEMP, TERMAL_TEST_RUN_ROOT) pair matching Rust
  // `resolve_test_temp_directory`.
  const longExplicitRunName = `run-${"r".repeat(52)}`;
  const overProductPattern = new RegExp(
    `Windows Rust fixture directory budget exceeded \\(68 bytes > 67 bytes for ${overProductWinTestsRoot.replaceAll("\\", "\\\\")}\\); set TERMAL_TEST_USER_TEMP to a shorter local path \\(at most 54 bytes\\)`,
    "u",
  );
  const directStageTempCases = [
    {
      label: "direct cargo.exe t --bin termal passes on 67-byte checkout with short user temp",
      stages: [{ name: "focused", command: "cargo.exe", args: ["t", "--bin", "termal"] }],
      launcherTemp: winShortUserTemp ?? userTemp,
      expectPass: true,
    },
    {
      label: "direct cargo.exe t --bin termal refuses 68-byte checkout before Cargo starts",
      rootDir: overWinRoot,
      stages: [{ name: "focused", command: "cargo.exe", args: ["t", "--bin", "termal"] }],
      launcherTemp: winShortUserTemp ?? userTemp,
      expectedError: new RegExp(`Windows Rust fixture directory budget exceeded for repository-local fixtures \\(68 bytes > 67 bytes for ${overWinRoot.replaceAll("\\", "\\\\")}\\\\\\.tmp\\)`, "u"),
    },
    {
      label: "direct cargo.exe with -u TERMAL_TEST_RUN_ROOT and short TERMAL_TEST_USER_TEMP=C:/t passes on over-budget launcher temp",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_RUN_ROOT", "TERMAL_TEST_USER_TEMP=C:/t", "cargo.exe", "test"] }],
      launcherTemp: overUserTemp,
      expectPass: true,
    },
    {
      label: "direct cargo.exe with -u TERMAL_TEST_RUN_ROOT and 68-byte product TERMAL_TEST_USER_TEMP refuses citing product tests dir without run-XXXXXX",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_RUN_ROOT", `TERMAL_TEST_USER_TEMP=${overProductWinTempRoot.replaceAll("\\", "/")}`, "cargo.exe", "test"] }],
      launcherTemp: winShortUserTemp ?? userTemp,
      expectedError: overProductPattern,
    },
    {
      label: "direct cargo.exe with -u TERMAL_TEST_RUN_ROOT and exact 67-byte product TERMAL_TEST_USER_TEMP passes without synthetic run-XXXXXX",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_RUN_ROOT", `TERMAL_TEST_USER_TEMP=${exactProductWinTempRoot.replaceAll("\\", "/")}`, "cargo.exe", "test"] }],
      launcherTemp: overUserTemp,
      expectPass: true,
    },
    {
      label: "direct cargo with explicit valid short TERMAL_TEST_USER_TEMP + TERMAL_TEST_RUN_ROOT passes on over-budget launcher temp",
      stages: [{ name: "focused", command: "env.exe", args: ["TERMAL_TEST_USER_TEMP=C:/t", "TERMAL_TEST_RUN_ROOT=C:/t/termal/tests/run-1", "cargo", "test"] }],
      launcherTemp: overUserTemp,
      expectPass: true,
    },
    {
      label: "direct cargo.exe accepts matching explicit temp pair whose ASCII drive letters differ only in case (c:/t vs C:/t)",
      stages: [{ name: "focused", command: "env.exe", args: ["TERMAL_TEST_USER_TEMP=c:/t", "TERMAL_TEST_RUN_ROOT=C:/t/termal/tests/run-1", "cargo.exe", "test"] }],
      launcherTemp: overUserTemp,
      expectPass: true,
    },
    {
      label: "direct cargo.exe accepts matching explicit temp pair with uppercase user temp and lowercase run-root drive (C:/t vs c:/t)",
      stages: [{ name: "focused", command: "env.exe", args: ["TERMAL_TEST_USER_TEMP=C:/t", "TERMAL_TEST_RUN_ROOT=c:/t/termal/tests/run-1", "cargo.exe", "test"] }],
      launcherTemp: overUserTemp,
      expectPass: true,
    },
    {
      label: "direct cargo.exe accepts inherited TERMAL_TEST_RUN_ROOT when overridden TERMAL_TEST_USER_TEMP matches short launcher root with opposite drive letter case",
      stages: [{
        name: "focused",
        command: "env.exe",
        args: [
          `TERMAL_TEST_USER_TEMP=${(
            winShortUserTemp
              ? winShortUserTemp.replace(/^([A-Za-z]):/u, (_, d) => `${d === d.toUpperCase() ? d.toLowerCase() : d.toUpperCase()}:`).replaceAll("\\", "/")
              : "c:/u"
          )}`,
          "cargo.exe",
          "test",
        ],
      }],
      launcherTemp: winShortUserTemp ?? userTemp,
      expectPass: true,
    },
    {
      label: "direct cargo.exe matches inherited TERMAL_TEST_RUN_ROOT despite opposite drive letter case, then refuses over-budget launcher temp",
      stages: [{
        name: "focused",
        command: "env.exe",
        args: [
          `TERMAL_TEST_USER_TEMP=${(process.platform === "win32" ? overUserTemp : overWinUserTempRoot)
            .replace(/^([A-Za-z]):/u, (_, drive) => `${drive === drive.toUpperCase() ? drive.toLowerCase() : drive.toUpperCase()}:`)
            .replaceAll("\\", "/")}`,
          "cargo.exe",
          "test",
        ],
      }],
      launcherTemp: overUserTemp,
      expectedError: overWinTempPattern,
    },
    {
      label: "direct cargo.exe still refuses explicit TERMAL_TEST_RUN_ROOT when a non-drive directory component differs in case",
      stages: [{ name: "focused", command: "env.exe", args: ["TERMAL_TEST_USER_TEMP=C:/t", "TERMAL_TEST_RUN_ROOT=C:/T/termal/tests/run-1", "cargo.exe", "test"] }],
      launcherTemp: winShortUserTemp ?? userTemp,
      expectedError: /Test run root must be a direct run-\* child/u,
    },
    {
      label: "direct cargo with explicit over-budget TERMAL_TEST_RUN_ROOT refuses citing the actual run name without misleading 43-byte wrapper hint",
      stages: [{ name: "focused", command: "env.exe", args: ["TERMAL_TEST_USER_TEMP=C:/t", `TERMAL_TEST_RUN_ROOT=C:/t/termal/tests/${longExplicitRunName}`, "cargo", "test"] }],
      launcherTemp: winShortUserTemp ?? userTemp,
      expectedError: new RegExp(`Windows Rust fixture directory budget exceeded \\(\\d+ bytes > 67 bytes for C:\\\\t\\\\termal\\\\tests\\\\${longExplicitRunName}\\); set TERMAL_TEST_USER_TEMP to a shorter local path or move the checkout to a shorter root`, "u"),
    },
    {
      label: "direct cargo.exe overriding only TERMAL_TEST_USER_TEMP does not drop inherited TERMAL_TEST_RUN_ROOT",
      stages: [{ name: "focused", command: "env.exe", args: ["TERMAL_TEST_USER_TEMP=C:/t", "cargo.exe", "test"] }],
      launcherTemp: overUserTemp,
      expectedError: /Test run root must be a direct run-\* child/u,
    },
    {
      label: "direct cargo.exe with mismatched explicit TERMAL_TEST_RUN_ROOT parent refuses instead of moving by basename",
      stages: [{ name: "focused", command: "env.exe", args: ["TERMAL_TEST_USER_TEMP=C:/t", "TERMAL_TEST_RUN_ROOT=C:/other/termal/tests/run-1", "cargo.exe", "test"] }],
      launcherTemp: winShortUserTemp ?? userTemp,
      expectedError: /Test run root must be a direct run-\* child/u,
    },
    {
      label: "direct cargo.exe distinguishes empty TERMAL_TEST_USER_TEMP='' from unset",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_RUN_ROOT", "TERMAL_TEST_USER_TEMP=", "cargo.exe", "test"] }],
      launcherTemp: winShortUserTemp ?? userTemp,
      expectedError: /User temp path must be absolute/u,
    },
    {
      label: "direct cargo.exe distinguishes empty TERMAL_TEST_RUN_ROOT='' from -u TERMAL_TEST_RUN_ROOT",
      stages: [{ name: "focused", command: "env.exe", args: ["TERMAL_TEST_USER_TEMP=C:/t", "TERMAL_TEST_RUN_ROOT=", "cargo.exe", "test"] }],
      launcherTemp: winShortUserTemp ?? userTemp,
      expectedError: /Test run root must be a direct run-\* child/u,
    },
    {
      label: "direct cargo.exe with env -i defers undetermined temp to runtime Rust validation without restoring parent USERPROFILE",
      stages: [{ name: "focused", command: "env.exe", args: ["-i", "cargo.exe", "test"] }],
      launcherTemp: overUserTemp,
      extraEnv: { USERPROFILE: overProductWinTempRoot },
      expectPass: true,
    },
    {
      label: "direct cargo.exe with env -i and over-budget explicit TMP refuses before Cargo starts",
      stages: [{ name: "focused", command: "env.exe", args: ["-i", `TMP=${overProductWinTempRoot.replaceAll("\\", "/")}`, "cargo.exe", "test"] }],
      launcherTemp: nestedExactUserTemp,
      expectedError: overProductPattern,
    },
    {
      label: "direct cargo.exe unsetting both TERMAL_TEST_USER_TEMP and TERMAL_TEST_RUN_ROOT refuses inherited 67 B launcher runRoot nested to 80 B without 54 B hint",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_USER_TEMP", "-u", "TERMAL_TEST_RUN_ROOT", "cargo.exe", "test", "--bin", "termal"] }],
      launcherTemp: exactRunUserTemp,
      expectedError: new RegExp(
        `Windows Rust fixture directory budget exceeded \\(80 bytes > 67 bytes for ${exactRunWinTestsRoot.replaceAll("\\", "\\\\")}\\\\run-XXXXXX\\\\termal\\\\tests\\); set TERMAL_TEST_USER_TEMP to a shorter local path or move the checkout to a shorter root`,
        "u",
      ),
    },
    {
      label: "direct cargo.exe unsetting both temp vars passes when inherited launcher runRoot is 54 B (nested 67 B exact)",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_USER_TEMP", "-u", "TERMAL_TEST_RUN_ROOT", "cargo.exe", "test", "--bin", "termal"] }],
      launcherTemp: nestedExactUserTemp,
      expectPass: true,
    },
    {
      label: "direct cargo.exe unsetting both temp vars refuses when inherited launcher runRoot is 55 B (nested 68 B > 67 B)",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_USER_TEMP", "-u", "TERMAL_TEST_RUN_ROOT", "cargo.exe", "test", "--bin", "termal"] }],
      launcherTemp: nestedOverUserTemp,
      expectedError: new RegExp(
        `Windows Rust fixture directory budget exceeded \\(68 bytes > 67 bytes for ${nestedOverWinTestsRoot.replaceAll("\\", "\\\\")}\\\\run-XXXXXX\\\\termal\\\\tests\\); set TERMAL_TEST_USER_TEMP to a shorter local path or move the checkout to a shorter root`,
        "u",
      ),
    },
    {
      label: "direct cargo.exe unsetting both temp vars honors explicit explicitRunRoot boundary (54 B -> 67 B PASS)",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_USER_TEMP", "-u", "TERMAL_TEST_RUN_ROOT", "cargo.exe", "test"] }],
      launcherTemp: nestedExactUserTemp,
      explicitRunRoot: join(nestedExactTestsRoot, "run-123456"),
      expectPass: true,
    },
    {
      label: "direct cargo.exe unsetting both temp vars honors explicit explicitRunRoot boundary (55 B -> 68 B REFUSE)",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_USER_TEMP", "-u", "TERMAL_TEST_RUN_ROOT", "cargo.exe", "test"] }],
      launcherTemp: nestedExactUserTemp,
      explicitRunRoot: join(nestedExactTestsRoot, "run-1234567"),
      expectedError: new RegExp(
        `Windows Rust fixture directory budget exceeded \\(68 bytes > 67 bytes for ${nestedExactWinTestsRoot.replaceAll("\\", "\\\\")}\\\\run-1234567\\\\termal\\\\tests\\); set TERMAL_TEST_USER_TEMP to a shorter local path or move the checkout to a shorter root`,
        "u",
      ),
    },
    {
      label: "direct cargo.exe fallback prefers TMP over TEMP (short TMP beats over-budget TEMP)",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_USER_TEMP", "-u", "TERMAL_TEST_RUN_ROOT", "TMP=C:/t", `TEMP=${overProductWinTempRoot.replaceAll("\\", "/")}`, "cargo.exe", "test"] }],
      launcherTemp: exactRunUserTemp,
      expectPass: true,
    },
    {
      label: "direct cargo.exe fallback prefers TMP over TEMP (over-budget TMP beats short TEMP)",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_USER_TEMP", "-u", "TERMAL_TEST_RUN_ROOT", `TMP=${overProductWinTempRoot.replaceAll("\\", "/")}`, "TEMP=C:/t", "cargo.exe", "test"] }],
      launcherTemp: nestedExactUserTemp,
      expectedError: overProductPattern,
    },
    {
      label: "direct cargo.exe fallback unsetting lowercase tmp falls through to explicit short TEMP",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_USER_TEMP", "-u", "TERMAL_TEST_RUN_ROOT", "-u", "tmp", "TEMP=C:/t", "cargo.exe", "test"] }],
      launcherTemp: exactRunUserTemp,
      expectPass: true,
    },
    {
      label: "direct cargo.exe fallback unsetting lowercase tmp falls through to explicit over-budget TEMP",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_USER_TEMP", "-u", "TERMAL_TEST_RUN_ROOT", "-u", "tmp", `TEMP=${overProductWinTempRoot.replaceAll("\\", "/")}`, "cargo.exe", "test"] }],
      launcherTemp: nestedExactUserTemp,
      expectedError: overProductPattern,
    },
    {
      label: "direct cargo.exe fallback with empty TMP= falls through to explicit short TEMP",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_USER_TEMP", "-u", "TERMAL_TEST_RUN_ROOT", "TMP=", "TEMP=C:/t", "cargo.exe", "test"] }],
      launcherTemp: exactRunUserTemp,
      expectPass: true,
    },
    {
      label: "direct cargo.exe fallback with empty TMP= falls through to inherited launcher runRoot in TEMP (67 B -> 80 B refusal)",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_USER_TEMP", "-u", "TERMAL_TEST_RUN_ROOT", "TMP=", "cargo.exe", "test"] }],
      launcherTemp: exactRunUserTemp,
      expectedError: new RegExp(
        `Windows Rust fixture directory budget exceeded \\(80 bytes > 67 bytes for ${exactRunWinTestsRoot.replaceAll("\\", "\\\\")}\\\\run-XXXXXX\\\\termal\\\\tests\\)`,
        "u",
      ),
    },
    {
      label: "direct cargo.exe fallback unsetting TMP and TEMP falls through to inherited USERPROFILE and ignores TMPDIR",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_USER_TEMP", "-u", "TERMAL_TEST_RUN_ROOT", "-u", "TMP", "-u", "TEMP", `TMPDIR=${overProductWinTempRoot.replaceAll("\\", "/")}`, "cargo.exe", "test"] }],
      launcherTemp: exactRunUserTemp,
      extraEnv: { USERPROFILE: "C:\\t" },
      expectPass: true,
    },
    {
      label: "direct cargo.exe fallback unsetting TMP and TEMP refuses over-budget inherited USERPROFILE",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_USER_TEMP", "-u", "TERMAL_TEST_RUN_ROOT", "-u", "TMP", "-u", "TEMP", "cargo.exe", "test"] }],
      launcherTemp: nestedExactUserTemp,
      extraEnv: { USERPROFILE: overProductWinTempRoot },
      expectedError: overProductPattern,
    },
    {
      label: "direct cargo.exe unsetting only TERMAL_TEST_USER_TEMP refuses mismatched inherited TERMAL_TEST_RUN_ROOT",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_USER_TEMP", "cargo.exe", "test"] }],
      launcherTemp: nestedExactUserTemp,
      expectedError: /Test run root must be a direct run-\* child/u,
    },
    {
      label: "direct cargo.exe unsetting TERMAL_TEST_USER_TEMP does not treat generated run-XXXXXX placeholder as lexical identity for explicit TERMAL_TEST_RUN_ROOT",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_USER_TEMP", `TERMAL_TEST_RUN_ROOT=${nestedExactWinTestsRoot.replaceAll("\\", "/")}/run-XXXXXX/termal/tests/run-1`, "cargo.exe", "test"] }],
      launcherTemp: nestedExactUserTemp,
      expectedError: /Test run root must be a direct run-\* child/u,
    },
    {
      label: "direct cargo.exe unsetting TERMAL_TEST_USER_TEMP with explicit TMP matching launcher root accepts inherited TERMAL_TEST_RUN_ROOT",
      stages: [{
        name: "focused",
        command: "env.exe",
        args: [
          "-u",
          "TERMAL_TEST_USER_TEMP",
          `TMP=${(
            winShortUserTemp
              ? winShortUserTemp.replace(/^([A-Za-z]):/u, (_, d) => `${d === d.toUpperCase() ? d.toLowerCase() : d.toUpperCase()}:`).replaceAll("\\", "/")
              : "c:/u"
          )}`,
          "cargo.exe",
          "test",
        ],
      }],
      launcherTemp: winShortUserTemp ?? userTemp,
      expectPass: true,
    },
    {
      label: "mixed direct plan on same checkout (override + inheriting cargo test) still refuses on over-budget launcher temp",
      stages: [
        { name: "override", command: "env.exe", args: ["-u", "TERMAL_TEST_RUN_ROOT", "TERMAL_TEST_USER_TEMP=C:/t", "cargo.exe", "test"] },
        { name: "inherit", command: "cargo", args: ["test"] },
      ],
      launcherTemp: overUserTemp,
      expectedError: overWinTempPattern,
    },
    {
      label: "direct cargo test --help with -u TERMAL_TEST_RUN_ROOT and short TERMAL_TEST_USER_TEMP passes on over-budget launcher temp",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_RUN_ROOT", "TERMAL_TEST_USER_TEMP=C:/t", "cargo", "test", "--help"] }],
      launcherTemp: overUserTemp,
      expectPass: true,
    },
    {
      label: "direct cargo.exe unsetting both temp vars with forward-slash UNC TMP at 68 B refuses before Cargo starts",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_USER_TEMP", "-u", "TERMAL_TEST_RUN_ROOT", `TMP=${uncOverDirectFwd}`, "cargo.exe", "test", "--bin", "termal"] }],
      launcherTemp: nestedExactUserTemp,
      expectedError: new RegExp(
        `Windows Rust fixture directory budget exceeded \\(68 bytes > 67 bytes for ${uncOverDirectWinRoot.replaceAll("\\", "\\\\")}\\\\termal\\\\tests\\)`,
        "u",
      ),
    },
    {
      label: "direct cargo.exe unsetting both temp vars with forward-slash UNC TMP at exact 67 B passes and measures UNC",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_USER_TEMP", "-u", "TERMAL_TEST_RUN_ROOT", `TMP=${uncExactDirectFwd}`, "cargo.exe", "test", "--bin", "termal"] }],
      launcherTemp: exactRunUserTemp,
      expectPass: true,
      expectUncProbe: uncExactDirectWinRoot,
    },
    {
      label: "direct cargo.exe accepts mixed forward-slash UNC USER with backslash UNC RUN",
      stages: [{ name: "focused", command: "env.exe", args: [`TERMAL_TEST_USER_TEMP=${uncShortFwd}`, `TERMAL_TEST_RUN_ROOT=${uncShortWinRoot}\\termal\\tests\\run-1`, "cargo.exe", "test"] }],
      launcherTemp: overUserTemp,
      expectPass: true,
      expectUncProbe: uncShortWinRoot,
    },
    {
      label: "direct cargo.exe accepts mixed backslash UNC USER with forward-slash UNC RUN",
      stages: [{ name: "focused", command: "env.exe", args: [`TERMAL_TEST_USER_TEMP=${uncShortWinRoot}`, `TERMAL_TEST_RUN_ROOT=${uncShortFwd}/termal/tests/run-1`, "cargo.exe", "test"] }],
      launcherTemp: overUserTemp,
      expectPass: true,
      expectUncProbe: uncShortWinRoot,
    },
    {
      label: "direct cargo.exe refuses foreign UNC share in TERMAL_TEST_RUN_ROOT",
      stages: [{ name: "focused", command: "env.exe", args: [`TERMAL_TEST_USER_TEMP=${uncShortFwd}`, "TERMAL_TEST_RUN_ROOT=//srv/other/t/termal/tests/run-1", "cargo.exe", "test"] }],
      launcherTemp: nestedExactUserTemp,
      expectedError: /Test run root must be a direct run-\* child/u,
    },
    {
      label: "direct cargo.exe refuses case-mismatched UNC share in TERMAL_TEST_RUN_ROOT without lowercasing full path",
      stages: [{ name: "focused", command: "env.exe", args: [`TERMAL_TEST_USER_TEMP=${uncShortFwd}`, "TERMAL_TEST_RUN_ROOT=//srv/SH/t/termal/tests/run-1", "cargo.exe", "test"] }],
      launcherTemp: nestedExactUserTemp,
      expectedError: /Test run root must be a direct run-\* child/u,
    },
    {
      label: "direct cargo.exe rejects parent traversal in forward-slash UNC TERMAL_TEST_USER_TEMP before normalization",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_RUN_ROOT", "TERMAL_TEST_USER_TEMP=//srv/sh/a/../b", "cargo.exe", "test"] }],
      launcherTemp: nestedExactUserTemp,
      expectedError: /must not contain parent traversal/u,
    },
    ...[
      "//",
      "//srv",
      "///tmp",
      "//?/C:/t",
      "\\/?/C:/t",
      "//./pipe",
      "/\\./pipe",
      "//../sh",
      "//srv/.",
      "//srv/..",
      "/c/t",
    ].map((nonUncValue) => ({
      label: `direct cargo.exe does not classify ${nonUncValue} as qualified Win32 UNC in TMP fallback`,
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_USER_TEMP", "-u", "TERMAL_TEST_RUN_ROOT", `TMP=${nonUncValue}`, "cargo.exe", "test"] }],
      launcherTemp: nestedExactUserTemp,
      expectPass: true,
      expectNoTempProbe: true,
    })),
    {
      label: "direct cargo test --help with -u TERMAL_TEST_RUN_ROOT and 68-byte TERMAL_TEST_USER_TEMP refuses without checkout check",
      stages: [{ name: "focused", command: "env.exe", args: ["-u", "TERMAL_TEST_RUN_ROOT", `TERMAL_TEST_USER_TEMP=${overProductWinTempRoot.replaceAll("\\", "/")}`, "cargo", "test", "--help"] }],
      launcherTemp: winShortUserTemp ?? userTemp,
      expectedError: overProductPattern,
    },
  ];
  for (const testCase of directStageTempCases) {
    observedSimulatedProbes.length = 0;
    const caseRoot = testCase.rootDir ?? exactWinRoot;
    const plan = windowsFixtureBudgetPlan({ root: caseRoot, stages: testCase.stages }, "win32");
    const callPrepare = () => prepareLauncherTestTemp({
      root: caseRoot,
      repositoryRoots: plan.repositoryRoots,
      wrapperInteropRoots: plan.wrapperInteropRoots,
      directTempStages: plan.directTempStages,
      env: {
        TERMAL_TEST_USER_TEMP: testCase.launcherTemp,
        ...(testCase.explicitRunRoot ? { TERMAL_TEST_RUN_ROOT: testCase.explicitRunRoot } : {}),
        ...(testCase.extraEnv ?? {}),
      },
      platform: "win32",
      enforceWindowsFixtureBudget: plan.mode,
      hasDirectWin32: Boolean(plan.hasDirectWin32),
      fsOps: winFsOps,
    });
    if (testCase.expectPass) {
      const prepared = callPrepare();
      cleanupLauncherTestTemp(prepared, { removeRunRoot: true });
      if (testCase.expectUncProbe) {
        assert.ok(
          observedSimulatedProbes.some((entry) => entry.op === "lstatSync" && entry.path === testCase.expectUncProbe),
          `${testCase.label}: expected UNC probe ${testCase.expectUncProbe}, saw ${JSON.stringify(observedSimulatedProbes)}`,
        );
      }
      if (testCase.expectNoTempProbe) {
        const isCaseRootProbe = (probePath) => (
          probePath === caseRoot ||
          probePath === `${caseRoot}\\.tmp` ||
          probePath === `${caseRoot}\\Cargo.toml` ||
          probePath === `${caseRoot}/Cargo.toml`
        );
        const unexpectedTempProbes = observedSimulatedProbes.filter((entry) => !isCaseRootProbe(entry.path));
        assert.deepEqual(
          unexpectedTempProbes,
          [],
          `${testCase.label}: unexpected simulated temp probes`,
        );
      }
    } else {
      assert.throws(callPrepare, testCase.expectedError, testCase.label);
    }
  }
});

test("prepareLauncherTestTemp does not infer WSL Windows interop from a mounted caller for bare PATH wrappers", (t) => {
  if (process.platform === "win32") {
    t.skip("WSL POSIX interop detection runs only on non-Windows hosts");
    return;
  }
  const scratch = mkdtempSync(join(testTempDirectory(), "wsl-bare-interop-"));
  t.after(() => rmSync(scratch, { recursive: true, force: true }));
  const binDir = join(scratch, "bin");
  const userTemp = join(scratch, "u");
  mkdirSync(binDir, { recursive: true });
  mkdirSync(userTemp, { recursive: true });
  for (const name of ["cargo", "cargo.exe"]) {
    const exe = join(binDir, name);
    writeFileSync(exe, "#!/bin/sh\nexit 0\n");
    chmodSync(exe, 0o755);
  }
  const mountedCaller = "/mnt/c/caller";
  const overWinTemp = `C:\\${"a".repeat(48)}\\termal\\tests`;
  const overWinRoot = `C:\\${"o".repeat(WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("C:\\\\.tmp", "utf8") + 1)}`;
  const baseEnv = {
    WSL_INTEROP: "/run/WSL/1",
    PATH: `${binDir}:${process.env.PATH ?? ""}`,
    TERMAL_TEST_USER_TEMP: userTemp,
  };
  const translateOverTemp = (posixPath) => {
    if (posixPath === overWinRoot) return overWinRoot;
    return overWinTemp;
  };

  // Deduplication keeps known-wrapper and bare-wrapper interop roots distinct.
  const combinedInteropPlan = windowsFixtureBudgetPlan({
    root: mountedCaller,
    stages: [
      { name: "known", command: "bash", args: ["-c", "exec scripts/test-rust.sh"] },
      { name: "bare", command: "bash", args: ["-c", "exec test-rust.sh"] },
    ],
  }, "linux");
  assert.equal(combinedInteropPlan.wrapperInteropRoots.length, 2);
  assert.equal(Boolean(combinedInteropPlan.wrapperInteropRoots[0].barePathLookup), false);
  assert.equal(combinedInteropPlan.wrapperInteropRoots[1].barePathLookup, true);

  // Bare `bash -c 'exec test-rust.sh'`, `bash test-rust.sh`, and unrecognized
  // fallback forms (even when later argv data contains a path-like `test-rust.sh`
  // or `env -C /mnt/c/...` is present) from `/mnt/c` with no Cargo pin and both
  // `cargo` + `cargo.exe` on `PATH` must NOT infer Windows interop from the
  // caller's `/mnt/c` directory.
  const nicePlainStage = { name: "focused", command: "nice", args: ["test-rust.sh"] };
  const niceSkipStage = { name: "focused", command: "nice", args: ["test-rust.sh", "--", "--skip", "fixtures/test-rust.sh"] };
  assert.deepEqual(
    windowsFixtureBudgetPlan({ root: mountedCaller, stages: [niceSkipStage] }, "linux"),
    windowsFixtureBudgetPlan({ root: mountedCaller, stages: [nicePlainStage] }, "linux"),
    "later libtest --skip argument data must produce the same fallback plan as plain nice test-rust.sh",
  );
  let hostMntLookups = 0;
  const noHostMntFsOps = {
    lstatSync: (p) => {
      if (String(p).startsWith("/mnt/")) {
        hostMntLookups += 1;
        throw Object.assign(new Error(`simulated ENOENT for ${p}`), { code: "ENOENT" });
      }
      return fs.lstatSync(p);
    },
    statSync: (p) => {
      if (String(p).startsWith("/mnt/")) {
        hostMntLookups += 1;
        throw Object.assign(new Error(`simulated ENOENT for ${p}`), { code: "ENOENT" });
      }
      return fs.statSync(p);
    },
    realpathSyncNative: (p) => {
      if (String(p).startsWith("/mnt/")) {
        hostMntLookups += 1;
        throw Object.assign(new Error(`simulated ENOENT for ${p}`), { code: "ENOENT" });
      }
      return fs.realpathSync.native(p);
    },
  };
  for (const [label, stage, expectEmptyRepoRoots] of [
    ["bare -c exec test-rust.sh", { name: "focused", command: "bash", args: ["-c", "exec test-rust.sh"] }, true],
    ["bare wrapper via env -C /mnt/c/work", { name: "focused", command: "env", args: ["-C", "/mnt/c/work", "bash", "-c", "exec test-rust.sh --bin termal"] }, false],
    ["bare script operand bash test-rust.sh", { name: "focused", command: "bash", args: ["test-rust.sh"] }, true],
    ["bare wrapper with manifest target", { name: "focused", command: "bash", args: ["-c", `exec test-rust.sh --manifest-path ${overWinRoot}\\Cargo.toml`] }, false],
    ["fallback nice test-rust.sh", nicePlainStage, true],
    ["fallback nice test-rust.sh with -- --skip fixtures/test-rust.sh", niceSkipStage, true],
    [
      "fallback env -C /mnt/c/work printf %s scripts/test-rust.sh (data arg only; pinned refusal is temp fallback only)",
      { name: "focused", command: "env", args: ["-C", "/mnt/c/work", "printf", "%s", "scripts/test-rust.sh"] },
      true,
    ],
    [
      "fallback bash.exe scripts/dispatch.sh scripts/test-rust.sh (temp-only fallback; unpinned WSL does not guess interop)",
      { name: "focused", command: "bash.exe", args: ["scripts/dispatch.sh", "scripts/test-rust.sh"] },
      true,
    ],
  ]) {
    const plan = windowsFixtureBudgetPlan({ root: mountedCaller, stages: [stage] }, "linux");
    assert.equal(plan.mode, "wrapper", label);
    if (expectEmptyRepoRoots) {
      assert.deepEqual(plan.repositoryRoots, [], label);
    } else if (label === "bare wrapper via env -C /mnt/c/work") {
      assert.equal(plan.repositoryRoots.length, 1, label);
      assert.equal(plan.repositoryRoots[0].barePathLookup, true, label);
      assert.equal(plan.repositoryRoots[0].skipRepositoryBudgetCheck, true, label);
      assert.deepEqual(plan.repositoryRoots[0].posixChdirs, ["/mnt/c/work"], label);
    }
    assert.equal(plan.wrapperInteropRoots.length, 1, label);
    assert.equal(plan.wrapperInteropRoots[0].barePathLookup, true, label);

    hostMntLookups = 0;
    const prepared = prepareLauncherTestTemp({
      root: mountedCaller,
      repositoryRoots: plan.repositoryRoots,
      wrapperInteropRoots: plan.wrapperInteropRoots,
      env: baseEnv,
      platform: "linux",
      enforceWindowsFixtureBudget: plan.mode,
      translateWslPath: translateOverTemp,
      fsOps: noHostMntFsOps,
    });
    cleanupLauncherTestTemp(prepared, { removeRunRoot: true });
    assert.equal(hostMntLookups, 0, `${label}: unpinned bare wrapper must not probe host /mnt`);

    // Empty `resolvedCargo` sentinel and native Linux `resolvedCargo` keep
    // Windows interop disabled; explicit `TERMAL_TEST_CARGO=cargo.exe` and
    // Windows `resolvedCargo` still enforce the Windows budget.
    for (const resolvedCargo of ["", join(binDir, "cargo")]) {
      const sentinelPrepared = prepareLauncherTestTemp({
        root: mountedCaller,
        repositoryRoots: plan.repositoryRoots,
        wrapperInteropRoots: plan.wrapperInteropRoots,
        env: baseEnv,
        platform: "linux",
        enforceWindowsFixtureBudget: plan.mode,
        resolvedCargo,
        translateWslPath: translateOverTemp,
        fsOps: noHostMntFsOps,
      });
      cleanupLauncherTestTemp(sentinelPrepared, { removeRunRoot: true });
    }
    assert.equal(hostMntLookups, 0, `${label}: Linux/empty resolvedCargo must not probe host /mnt`);

    assert.throws(
      () => prepareLauncherTestTemp({
        root: mountedCaller,
        repositoryRoots: plan.repositoryRoots,
        wrapperInteropRoots: plan.wrapperInteropRoots,
        env: { ...baseEnv, TERMAL_TEST_CARGO: "cargo.exe" },
        platform: "linux",
        enforceWindowsFixtureBudget: plan.mode,
        translateWslPath: translateOverTemp,
        fsOps: noHostMntFsOps,
      }),
      /Windows Rust fixture directory budget exceeded|cannot canonicalize Windows checkout target/u,
      `${label}: explicit TERMAL_TEST_CARGO=cargo.exe must enforce Windows budget`,
    );

    assert.throws(
      () => prepareLauncherTestTemp({
        root: mountedCaller,
        repositoryRoots: plan.repositoryRoots,
        wrapperInteropRoots: plan.wrapperInteropRoots,
        env: baseEnv,
        platform: "linux",
        enforceWindowsFixtureBudget: plan.mode,
        resolvedCargo: join(binDir, "cargo.exe"),
        translateWslPath: translateOverTemp,
        fsOps: noHostMntFsOps,
      }),
      /Windows Rust fixture directory budget exceeded|cannot canonicalize Windows checkout target/u,
      `${label}: Windows resolvedCargo pin must enforce Windows budget`,
    );
  }

  // A bare wrapper in one stage must not suppress Windows interop checks for
  // another known `/mnt/c` wrapper stage in the same run.
  assert.throws(
    () => prepareLauncherTestTemp({
      root: mountedCaller,
      repositoryRoots: [],
      wrapperInteropRoots: combinedInteropPlan.wrapperInteropRoots,
      env: baseEnv,
      platform: "linux",
      enforceWindowsFixtureBudget: combinedInteropPlan.mode,
      translateWslPath: translateOverTemp,
    }),
    /Windows Rust fixture directory budget exceeded/u,
    "known /mnt/c wrapper stage must still enforce Windows budget alongside bare wrapper stage",
  );

  // Stage-local `TERMAL_TEST_USER_TEMP` overrides under WSL Windows Cargo
  // interop follow the same per-stage temp rule without treating Windows paths
  // like `C:/t` as local Linux paths or disabling launcher temp checks for
  // inheriting / direct-win32 stages.
  const wslShortOverrideDir = join(scratch, "wsl-short-override");
  const wslLongOverrideDir = join(scratch, "wsl long override");
  const quotePosixShellArg = (value) => `'${String(value).replaceAll("'", "'\\''")}'`;
  mkdirSync(wslShortOverrideDir, { recursive: true });
  mkdirSync(wslLongOverrideDir, { recursive: true });
  const canonicalShortOverride = fs.realpathSync.native(wslShortOverrideDir);
  const canonicalLongOverride = fs.realpathSync.native(wslLongOverrideDir);
  const longOverrideWinRoot = `C:\\${"l".repeat(48)}`;
  const longOverrideWinTests = `${longOverrideWinRoot}\\termal\\tests`;
  // Mirror real `wslpath -w`: only existing ancestors translate cleanly;
  // non-existent nested `<override>/termal/tests` subpaths fail with ENOENT.
  const translateWslStageTemp = (inputPath, _env, direction) => {
    if (direction === "to-posix") return "";
    if (inputPath === overWinRoot) return overWinRoot;
    if (inputPath === canonicalShortOverride) return "C:\\t";
    if (inputPath === canonicalLongOverride) return longOverrideWinRoot;
    if (inputPath.startsWith(`${canonicalShortOverride}/`) || inputPath.startsWith(`${canonicalLongOverride}/`)) {
      throw new Error(`wslpath: ${inputPath}: No such file or directory`);
    }
    return overWinTemp;
  };
  const shortLauncherTemp = join(scratch, "wsl-short-launcher");
  mkdirSync(shortLauncherTemp, { recursive: true });
  const canonicalShortLauncher = fs.realpathSync.native(shortLauncherTemp);
  const translateShortLauncherLongOverride = (inputPath, _env, direction) => {
    if (direction === "to-posix") return "";
    if (inputPath === join(canonicalShortLauncher, "termal", "tests")) return "C:\\s\\termal\\tests";
    if (inputPath === canonicalLongOverride) return longOverrideWinRoot;
    if (inputPath.startsWith(`${canonicalLongOverride}/`)) {
      throw new Error(`wslpath: ${inputPath}: No such file or directory`);
    }
    return overWinTemp;
  };

  // Short POSIX override on pinned Windows wrapper passes even when launcher temp is over budget,
  // without creating `<override>/termal` in preflight.
  const wslShortOverridePlan = windowsFixtureBudgetPlan({
    root: mountedCaller,
    stages: [{
      name: "focused",
      command: "bash",
      args: ["-c", `TERMAL_TEST_USER_TEMP=${quotePosixShellArg(wslShortOverrideDir)} TERMAL_TEST_CARGO=cargo.exe exec scripts/test-rust.sh --bin termal`],
    }],
  }, "linux");
  assert.equal(wslShortOverridePlan.mode, "wrapper");
  assert.equal(wslShortOverridePlan.wrapperInteropRoots.length, 1);
  assert.equal(wslShortOverridePlan.wrapperInteropRoots[0].envOverrides?.set?.TERMAL_TEST_USER_TEMP, wslShortOverrideDir);
  const wslShortOverridePrepared = prepareLauncherTestTemp({
    root: mountedCaller,
    repositoryRoots: [],
    wrapperInteropRoots: wslShortOverridePlan.wrapperInteropRoots,
    env: baseEnv,
    platform: "linux",
    enforceWindowsFixtureBudget: wslShortOverridePlan.mode,
    translateWslPath: translateWslStageTemp,
  });
  cleanupLauncherTestTemp(wslShortOverridePrepared, { removeRunRoot: true });
  assert.equal(existsSync(join(wslShortOverrideDir, "termal")), false, "preflight must not create override directories");

  // Long POSIX override on pinned Windows wrapper refuses citing the actual long override target
  // without creating `<override>/termal` in preflight.
  const wslLongOverridePlan = windowsFixtureBudgetPlan({
    root: mountedCaller,
    stages: [{
      name: "focused",
      command: "bash",
      args: ["-c", `TERMAL_TEST_USER_TEMP=${quotePosixShellArg(wslLongOverrideDir)} TERMAL_TEST_CARGO=cargo.exe exec scripts/test-rust.sh --bin termal`],
    }],
  }, "linux");
  assert.equal(wslLongOverridePlan.mode, "wrapper");
  assert.equal(wslLongOverridePlan.wrapperInteropRoots.length, 1);
  assert.equal(wslLongOverridePlan.wrapperInteropRoots[0].envOverrides?.set?.TERMAL_TEST_USER_TEMP, wslLongOverrideDir);
  assert.throws(
    () => prepareLauncherTestTemp({
      root: mountedCaller,
      repositoryRoots: [],
      wrapperInteropRoots: wslLongOverridePlan.wrapperInteropRoots,
      env: { ...baseEnv, TERMAL_TEST_USER_TEMP: shortLauncherTemp },
      platform: "linux",
      enforceWindowsFixtureBudget: wslLongOverridePlan.mode,
      translateWslPath: translateShortLauncherLongOverride,
    }),
    new RegExp(`Windows Rust fixture directory budget exceeded \\(\\d+ bytes > 67 bytes for ${longOverrideWinTests.replaceAll("\\", "\\\\")}\\\\run-XXXXXX\\)`, "u"),
    "WSL pinned wrapper with long stage TERMAL_TEST_USER_TEMP must refuse citing the actual long target",
  );
  assert.equal(existsSync(join(wslLongOverrideDir, "termal")), false, "preflight refusal must not create override directories");

  // Invalid Windows backslash traversal on WSL pinned wrapper is not swallowed.
  const wslBadTraversalPlan = windowsFixtureBudgetPlan({
    root: mountedCaller,
    stages: [{
      name: "focused",
      command: "bash",
      args: ["-c", "TERMAL_TEST_USER_TEMP='C:\\t\\..\\bad' TERMAL_TEST_CARGO=cargo.exe exec scripts/test-rust.sh --bin termal"],
    }],
  }, "linux");
  assert.throws(
    () => prepareLauncherTestTemp({
      root: mountedCaller,
      repositoryRoots: [],
      wrapperInteropRoots: wslBadTraversalPlan.wrapperInteropRoots,
      env: baseEnv,
      platform: "linux",
      enforceWindowsFixtureBudget: wslBadTraversalPlan.mode,
      translateWslPath: translateWslStageTemp,
    }),
    /must not contain parent traversal/u,
    "WSL pinned wrapper with Windows backslash traversal in TERMAL_TEST_USER_TEMP must refuse",
  );

  // Windows-style `C:/t` override under WSL without `-u` mapping must not be
  // measured as a local Linux path and must not falsely refuse on launcher temp.
  const wslWinStyleOverridePlan = windowsFixtureBudgetPlan({
    root: mountedCaller,
    stages: [{
      name: "focused",
      command: "bash",
      args: ["-c", "TERMAL_TEST_USER_TEMP=C:/t TERMAL_TEST_CARGO=cargo.exe exec scripts/test-rust.sh --bin termal"],
    }],
  }, "linux");
  const wslWinStylePrepared = prepareLauncherTestTemp({
    root: mountedCaller,
    repositoryRoots: [],
    wrapperInteropRoots: wslWinStyleOverridePlan.wrapperInteropRoots,
    env: baseEnv,
    platform: "linux",
    enforceWindowsFixtureBudget: wslWinStyleOverridePlan.mode,
    translateWslPath: translateWslStageTemp,
  });
  cleanupLauncherTestTemp(wslWinStylePrepared, { removeRunRoot: true });

  // Linux Cargo control with long override still has no Windows budget limit.
  const wslLinuxControlPlan = windowsFixtureBudgetPlan({
    root: mountedCaller,
    stages: [{
      name: "focused",
      command: "bash",
      args: ["-c", `TERMAL_TEST_USER_TEMP=${quotePosixShellArg(wslLongOverrideDir)} TERMAL_TEST_CARGO=cargo exec scripts/test-rust.sh --bin termal`],
    }],
  }, "linux");
  assert.equal(wslLinuxControlPlan.mode, "wrapper");
  assert.equal(wslLinuxControlPlan.wrapperInteropRoots.length, 1);
  assert.equal(wslLinuxControlPlan.wrapperInteropRoots[0].envOverrides?.set?.TERMAL_TEST_USER_TEMP, wslLongOverrideDir);
  assert.equal(wslLinuxControlPlan.wrapperInteropRoots[0].envOverrides?.set?.TERMAL_TEST_CARGO, "cargo");
  const wslLinuxControlPrepared = prepareLauncherTestTemp({
    root: mountedCaller,
    repositoryRoots: [],
    wrapperInteropRoots: wslLinuxControlPlan.wrapperInteropRoots,
    env: baseEnv,
    platform: "linux",
    enforceWindowsFixtureBudget: wslLinuxControlPlan.mode,
    translateWslPath: translateWslStageTemp,
  });
  cleanupLauncherTestTemp(wslLinuxControlPrepared, { removeRunRoot: true });

  // Mixed WSL plan (short wrapper override + direct cargo.exe --help) still
  // refuses on over-budget launcher temp.
  const wslMixedDirectPlan = windowsFixtureBudgetPlan({
    root: mountedCaller,
    stages: [
      {
        name: "wrapper",
        command: "bash",
        args: ["-c", `TERMAL_TEST_USER_TEMP=${quotePosixShellArg(wslShortOverrideDir)} TERMAL_TEST_CARGO=cargo.exe exec scripts/test-rust.sh --bin termal`],
      },
      { name: "win-help", command: "cargo.exe", args: ["test", "--help"] },
    ],
  }, "linux");
  assert.equal(wslMixedDirectPlan.mode, "wrapper");
  assert.equal(wslMixedDirectPlan.hasDirectWin32, true);
  assert.equal(wslMixedDirectPlan.wrapperInteropRoots.length, 1);
  assert.equal(wslMixedDirectPlan.wrapperInteropRoots[0].envOverrides?.set?.TERMAL_TEST_USER_TEMP, wslShortOverrideDir);
  assert.throws(
    () => prepareLauncherTestTemp({
      root: mountedCaller,
      repositoryRoots: [],
      wrapperInteropRoots: wslMixedDirectPlan.wrapperInteropRoots,
      env: baseEnv,
      platform: "linux",
      enforceWindowsFixtureBudget: wslMixedDirectPlan.mode,
      hasDirectWin32: Boolean(wslMixedDirectPlan.hasDirectWin32),
      translateWslPath: translateWslStageTemp,
    }),
    new RegExp(`Windows Rust fixture directory budget exceeded \\(\\d+ bytes > 67 bytes for ${overWinTemp.replaceAll("\\", "\\\\")}\\\\run-XXXXXX\\)`, "u"),
    "mixed WSL plan with direct cargo.exe --help must still check launcher temp",
  );
});
