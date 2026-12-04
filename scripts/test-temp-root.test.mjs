// Owns regression coverage for test-run containment and cleanup. Does not run
// Cargo or touch the user's historical temporary files.
import assert from "node:assert/strict";
import fs from "node:fs";
import { chmodSync, copyFileSync, mkdirSync, mkdtempSync, existsSync, readdirSync, rmSync, writeFileSync, utimesSync, symlinkSync } from "node:fs";
import { syncBuiltinESMExports } from "node:module";
import { execFile, execFileSync, spawnSync } from "node:child_process";
import { tmpdir } from "node:os";
import { basename, delimiter, dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import test, { describe } from "node:test";
import {
  applyTestTempEnvironment,
  cleanupLauncherTestTemp,
  prepareLauncherTestTemp,
  runInTestTemp,
  sweepStaleTestRuns,
  testTempDirectory,
  WINDOWS_FIXTURE_DIRECTORY_BUDGET,
  wslWrapperUsesWindowsInterop,
} from "./test-temp-root.mjs";
import { isolatedGitEnvironment } from "./git-environment.mjs";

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

test("a leftover in the run root fails a green run and keeps the root for inspection", async (t) => {
  const userTemp = sandbox(t);
  const messages = [];
  const result = await runInTestTemp(process.execPath, ["-e", `
    const fs = require('node:fs');
    const path = require('node:path');
    fs.writeFileSync(path.join(process.env.TEMP, 'leftover.sqlite'), 'evidence');
  `], { userTemp, report: (message) => messages.push(message) });
  assert.equal(result.exitCode, 1);
  assert.equal(existsSync(join(result.runRoot, "leftover.sqlite")), true);
  const cleanup = messages.find((message) => message.startsWith("Test temp cleanup:"));
  assert.match(cleanup ?? "", /1 remaining entries/);
  assert.match(cleanup ?? "", /leftover\.sqlite/);
  assert(
    messages.some((message) => message.includes("left entries in its run root") && message.includes(result.runRoot)),
    messages.join("\n"),
  );
});

test("the leftover report names the test that created each leftover root", async (t) => {
  const userTemp = sandbox(t);
  const messages = [];
  const result = await runInTestTemp(process.execPath, ["-e", `
    const fs = require('node:fs');
    const path = require('node:path');
    fs.mkdirSync(path.join(process.env.TEMP, 'termal-test-state-1'));
    fs.writeFileSync(path.join(process.env.TEMP, 'termal-test-state-1.owner'), 'tests::persist::keeps_a_root');
  `], { userTemp, report: (message) => messages.push(message) });
  assert.equal(result.exitCode, 1);
  assert(
    messages.some((message) => message === "Test temp leftover termal-test-state-1 was created by tests::persist::keeps_a_root"),
    messages.join("\n"),
  );
});

// The owner report reads at most 512 bytes of a plain file and prints one
// line: whole characters only, with no control or bidirectional characters.
async function leftoverOwners(t, source) {
  const messages = [];
  const result = await runInTestTemp(process.execPath, ["-e", `
    const fs = require('node:fs');
    const path = require('node:path');
    const temp = process.env.TEMP;
    ${source}
  `], { userTemp: sandbox(t), report: (message) => messages.push(message) });
  assert.equal(result.exitCode, 1);
  return messages.filter((message) => message.startsWith("Test temp leftover "));
}

test("an oversized owner marker is cut at its byte bound on a whole character", async (t) => {
  // 1000 three-byte characters: 512 bytes hold 170 of them and part of one.
  const owners = await leftoverOwners(t, `
    fs.writeFileSync(path.join(temp, 'big.owner'), '\\u20ac'.repeat(1000));
  `);
  assert.deepEqual(owners, [`Test temp leftover big was created by ${"\u20ac".repeat(170)}`]);
});

test("owner markers that are not plain files are named, never followed", async (t) => {
  const owners = await leftoverOwners(t, `
    fs.mkdirSync(path.join(temp, 'folder.owner'));
    const outside = path.join(temp, 'outside');
    fs.mkdirSync(outside);
    fs.writeFileSync(path.join(outside, 'secret'), 'tests::outside');
    fs.symlinkSync(outside, path.join(temp, 'linked.owner'), process.platform === 'win32' ? 'junction' : 'dir');
  `);
  assert.deepEqual(owners.sort(), [
    "Test temp leftover folder was created by (owner marker is not a plain file)",
    "Test temp leftover linked was created by (owner marker is not a plain file)",
  ]);
});

test("owner report lines carry no control, line-separator or bidirectional characters", async (t) => {
  const owners = await leftoverOwners(t, `
    fs.writeFileSync(path.join(temp, 'name\\u202eeman.owner'), 'tests::\\u009b31mred\\u2028line\\u2066x');
  `);
  assert.deepEqual(owners, ["Test temp leftover name eman was created by tests:: 31mred line x"]);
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
  assert.equal(result.beforeCount, 0);
  assert.equal(result.afterCount, 0);
  assert.equal(existsSync(result.runRoot), false);
});

test("failed runs retain evidence and preserve the child's exit code", async (t) => {
  const result = await child(sandbox(t), "process.exit(23)");
  assert.equal(result.exitCode, 23);
  assert.equal(existsSync(result.runRoot), true);
});

test("a new root-level artifact fails a green child without deleting the artifact", async (t) => {
  const userTemp = sandbox(t);
  const result = await child(userTemp, `
    require('node:fs').writeFileSync(require('node:path').join(process.env.TERMAL_TEST_USER_TEMP, 'termal-escaped'), 'evidence');
  `);
  assert.notEqual(result.exitCode, 0);
  assert.equal(result.afterCount - result.beforeCount, 1);
  assert.equal(existsSync(join(userTemp, "termal-escaped")), true);
});

test("existing root-level entries are counted, not deleted or blamed on this run", async (t) => {
  const userTemp = sandbox(t);
  mkdirSync(join(userTemp, "termal-existing"));
  const result = await child(userTemp, "");
  assert.equal(result.exitCode, 0);
  assert.equal(result.beforeCount, 1);
  assert.equal(result.afterCount, 1);
  assert.equal(existsSync(join(userTemp, "termal-existing")), true);
});

test("a same-count replacement still fails containment and preserves evidence", async (t) => {
  const userTemp = sandbox(t);
  writeFileSync(join(userTemp, "termal-old"), "old");
  const result = await child(userTemp, `
    const fs = require('node:fs');
    const path = require('node:path');
    fs.unlinkSync(path.join(process.env.TERMAL_TEST_USER_TEMP, 'termal-old'));
    fs.writeFileSync(path.join(process.env.TERMAL_TEST_USER_TEMP, 'termal-new'), 'new');
  `);
  assert.equal(result.beforeCount, result.afterCount);
  assert.notEqual(result.exitCode, 0);
  assert(existsSync(join(userTemp, "termal-new")));
  assert(existsSync(result.runRoot));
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

test("a failed removal of a clean green run reports the OS error without retry", async (t) => {
  const userTemp = sandbox(t);
  const originalRemove = fs.rmSync;
  let removals = 0;
  const mock = t.mock.method(fs, "rmSync", () => {
    removals += 1;
    throw Object.assign(new Error("injected removal failure"), { code: "EBUSY", errno: -16 });
  });
  syncBuiltinESMExports();
  try {
    // The child leaves nothing behind, so the wrapper removes the run root,
    // and that one removal fails.
    await assert.rejects(child(userTemp, ""), (error) => {
      assert.match(error.message, /EBUSY/);
      assert.match(error.message, /-16/);
      assert(error.message.includes(userTemp));
      return true;
    });
    assert.equal(removals, 1);
    const [run] = readdirSync(join(userTemp, "termal", "tests"));
    assert(existsSync(join(userTemp, "termal", "tests", run)));
  } finally {
    mock.mock.restore();
    fs.rmSync = originalRemove;
    syncBuiltinESMExports();
  }
});

test("another product's new entries are informational, not TermAl failures", async (t) => {
  const userTemp = sandbox(t);
  const messages = [];
  const result = await runInTestTemp(process.execPath, ["-e", `
    require('node:fs').mkdirSync(require('node:path').join(process.env.TERMAL_TEST_USER_TEMP, 'codenav-concurrent'));
  `], { userTemp, report: (message) => messages.push(message) });
  assert.equal(result.exitCode, 0);
  assert.equal(result.afterCount, 0);
  assert(messages.some((message) => message.includes("codenav- before=0, after=1, delta=1")));
  assert.equal(existsSync(join(userTemp, "codenav-concurrent")), true);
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
  await assert.rejects(child(userTemp, `
    const fs = require('node:fs');
    fs.rmSync(process.env.TERMAL_TEST_RUN_ROOT, { recursive: true });
    fs.writeFileSync(process.env.TERMAL_TEST_RUN_ROOT, 'replacement evidence');
  `), /not a plain directory/);
  assert.equal(readdirSync(join(userTemp, "termal", "tests")).length, 1);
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

function createRustWrapperFixture(t) {
  const root = mkdtempSync(join(testTempDirectory(), "rust-wrapper-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const repoDir = join(root, "repo");
  const scriptsDir = join(repoDir, "scripts");
  const tempDir = join(root, "temp");
  const shimDir = join(root, "bin");
  mkdirSync(scriptsDir, { recursive: true });
  mkdirSync(tempDir, { recursive: true });
  mkdirSync(shimDir, { recursive: true });
  for (const file of ["test-rust.sh", "test-temp-root.mjs", "git-environment.mjs"]) {
    const dst = join(scriptsDir, file);
    copyFileSync(join(repoScriptsDir, file), dst);
    if (process.platform !== "win32" && file.endsWith(".sh")) chmodSync(dst, 0o755);
  }
  writeFileSync(
    join(repoDir, "test"),
    'console.log("STUB_RUST_TEST_THREADS=" + (process.env.RUST_TEST_THREADS ?? ""));\n' +
      'console.log("STUB_ARGS=" + JSON.stringify(process.argv.slice(2)));\n',
  );
  return {
    root,
    repoDir,
    tempDir,
    shimDir,
    writeShim(name, body) {
      const shimPath = join(shimDir, name);
      writeFileSync(shimPath, `#!/bin/sh\n${body}\n`);
      if (process.platform !== "win32") chmodSync(shimPath, 0o755);
    },
    run({ preCommand = "", extraEnv = {}, args = [], sourceViaUlimitMock = false } = {}) {
      const shell = resolvePosixShell();
      const env = { ...process.env };
      delete env.TERMAL_TEST_THREADS;
      delete env.RUST_TEST_THREADS;
      delete env.TERMAL_TEST_FD_LIMIT;
      delete env.TERMAL_TEST_RUN_ROOT;
      env.TERMAL_TEST_SHIM_DIR = shimDir;
      env.TERMAL_TEST_CARGO = process.execPath;
      env.TERMAL_TEST_USER_TEMP = tempDir;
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
      return spawnSync(shell, shellArgs, { cwd: repoDir, env, encoding: "utf8" });
    },
    async runAsync({ preCommand = "", extraEnv = {}, args = [], sourceViaUlimitMock = false } = {}) {
      const shell = resolvePosixShell();
      const env = { ...process.env };
      delete env.TERMAL_TEST_THREADS;
      delete env.RUST_TEST_THREADS;
      delete env.TERMAL_TEST_FD_LIMIT;
      delete env.TERMAL_TEST_RUN_ROOT;
      env.TERMAL_TEST_SHIM_DIR = shimDir;
      env.TERMAL_TEST_CARGO = process.execPath;
      env.TERMAL_TEST_USER_TEMP = tempDir;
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
        return {
          status: typeof error.code === "number" ? error.code : 1,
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
  assert.throws(
    () => prepareLauncherTestTemp({
      root: main,
      env: { ...env, TERMAL_TEST_USER_TEMP: longUserTemp },
      platform: "win32",
      enforceWindowsFixtureBudget: true,
    }),
    /Windows Rust fixture directory budget exceeded/u,
  );
  // Refusal happens before creating a launcher-owned or explicit run-* directory.
  const testsDir = join(longUserTemp, "termal", "tests");
  assert.deepEqual(existsSync(testsDir) ? readdirSync(testsDir) : [], []);
  const explicitLongRun = join(testsDir, "run-explicit-over-budget");
  assert.throws(
    () => prepareLauncherTestTemp({
      root: main,
      env: { ...env, TERMAL_TEST_USER_TEMP: longUserTemp, TERMAL_TEST_RUN_ROOT: explicitLongRun },
      platform: "win32",
      enforceWindowsFixtureBudget: true,
    }),
    /Windows Rust fixture directory budget exceeded/u,
  );
  assert.equal(existsSync(explicitLongRun), false);

  // For direct focused cargo test on Windows, a short explicit run-x child that
  // fits exactly within the 67-byte canonical UTF-8 budget is accepted even
  // when a wrapper's generated run-XXXXXX sibling would exceed 67 bytes.
  if (process.platform === "win32") {
    const repoCommonGit = fs.realpathSync.native(resolve(
      dirname(repoScriptsDir),
      execFileSync("git", ["rev-parse", "--git-common-dir"], {
        cwd: dirname(repoScriptsDir), env, encoding: "utf8", windowsHide: true,
      }).trim(),
    ));
    const repoTmp = join(dirname(repoCommonGit), ".tmp");
    mkdirSync(repoTmp, { recursive: true });
    const shortDir = mkdtempSync(join(repoTmp, "b"));
    t.after(() => rmSync(shortDir, { recursive: true, force: true }));
    const canonicalShortDir = fs.realpathSync.native(shortDir).replace(/^\\\\\?\\/, "");
    const targetUserTempBytes = WINDOWS_FIXTURE_DIRECTORY_BUDGET - Buffer.byteLength("\\termal\\tests\\run-x", "utf8");
    const padBytes = targetUserTempBytes - Buffer.byteLength(canonicalShortDir, "utf8") - 1;
    if (padBytes > 0) {
      const exactUserTemp = join(canonicalShortDir, "p".repeat(padBytes));
      const exactRunRoot = join(exactUserTemp, "termal", "tests", "run-x");
      const directFit = prepareLauncherTestTemp({
        root: main,
        env: { ...env, TERMAL_TEST_USER_TEMP: exactUserTemp, TERMAL_TEST_RUN_ROOT: exactRunRoot },
        platform: "win32",
        enforceWindowsFixtureBudget: "direct",
      });
      assert.equal(directFit.runRoot, resolve(exactRunRoot));
      assert.equal(
        Buffer.byteLength(fs.realpathSync.native(directFit.runRoot).replace(/^\\\\\?\\/, ""), "utf8"),
        WINDOWS_FIXTURE_DIRECTORY_BUDGET,
      );
      assert.equal(cleanupLauncherTestTemp(directFit, { removeRunRoot: true }).removed, false);
      assert.throws(
        () => prepareLauncherTestTemp({
          root: main,
          env: { ...env, TERMAL_TEST_USER_TEMP: exactUserTemp, TERMAL_TEST_RUN_ROOT: exactRunRoot },
          platform: "win32",
          enforceWindowsFixtureBudget: "wrapper",
        }),
        /Windows Rust fixture directory budget exceeded/u,
      );
    } else {
      t.diagnostic(`skipped exact 67-byte Windows budget check: checkout path too deep (${canonicalShortDir})`);
    }
  }
});

test("scripts/test-rust.sh forwards translated TERMAL_TEST_USER_TEMP across WSL Windows interop", (t) => {
  const fixture = createRustWrapperFixture(t);
  fixture.writeShim("uname", "echo Linux");
  fixture.writeShim("nproc", "echo 8");
  fixture.writeShim("cargo.exe", "echo stub-cargo");
  fixture.writeShim("wslpath", 'printf "C:\\\\win-path\\\\%s\\n" "$(basename "$2")"');
  fixture.writeShim(
    "node.exe",
    'printf "INTEROP_USER_TEMP=%s\\nINTEROP_WSLENV=%s\\n" "${TERMAL_TEST_USER_TEMP:-}" "${WSLENV:-}"',
  );

  for (const [initialWslenv, expectedWslenv] of [
    ["", "RUST_TEST_THREADS:TERMAL_TEST_USER_TEMP"],
    ["TERMAL_TEST_USER_TEMP/l", "RUST_TEST_THREADS:TERMAL_TEST_USER_TEMP"],
    ["TERMAL_TEST_USER_TEMP/u", "RUST_TEST_THREADS:TERMAL_TEST_USER_TEMP"],
    ["FOO/p:TERMAL_TEST_USER_TEMP/pu:BAR", "FOO/p:BAR:RUST_TEST_THREADS:TERMAL_TEST_USER_TEMP"],
    ["TERMAL_TEST_USER_TEMP/p", "RUST_TEST_THREADS:TERMAL_TEST_USER_TEMP"],
  ]) {
    const result = fixture.run({
      extraEnv: {
        WSL_INTEROP: "1",
        WSLENV: initialWslenv,
        TERMAL_TEST_CARGO: "cargo.exe",
        TERMAL_TEST_USER_TEMP: "/mnt/c/repo/.tmp/t",
      },
    });
    assert.equal(result.status, 0, `WSLENV=${initialWslenv}\nstderr:\n${result.stderr}\nstdout:\n${result.stdout}`);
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

  const wslPathScript = writeExecutableShim(
    "wslpath",
    'if [ "$1" != "-w" ]; then exit 2; fi\nprintf "%s\\n" "$TERMAL_TEST_FAKE_WIN_PATH"',
  );
  assert.equal(existsSync(wslPathScript), true);

  const makeInteropOptions = (fakeWinPath, extra = {}) => {
    const interopEnv = {
      ...wslBaseEnv,
      WSL_INTEROP: "1",
      TERMAL_TEST_CARGO: "cargo.exe",
      TERMAL_TEST_USER_TEMP: longUserTemp,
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
      options.translateWslPath = () => fakeWinPath;
    }
    return options;
  };

  assert.throws(
    () => prepareLauncherTestTemp(makeInteropOptions(overBudgetWinTests)),
    /Windows Rust fixture directory budget exceeded/u,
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
    /Windows Rust fixture directory budget exceeded/u,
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
