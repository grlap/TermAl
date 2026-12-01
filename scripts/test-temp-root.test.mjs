// Owns regression coverage for test-run containment and cleanup. Does not run
// Cargo or touch the user's historical temporary files.
import assert from "node:assert/strict";
import fs from "node:fs";
import { chmodSync, copyFileSync, mkdirSync, mkdtempSync, existsSync, readdirSync, rmSync, writeFileSync, utimesSync, symlinkSync } from "node:fs";
import { syncBuiltinESMExports } from "node:module";
import { spawnSync } from "node:child_process";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import test from "node:test";
import { runInTestTemp, sweepStaleTestRuns, testTempDirectory } from "./test-temp-root.mjs";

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

test("scripts/test-rust.sh preserves override precedence and rejects invalid values", (t) => {
  const fixture = createRustWrapperFixture(t);
  fixture.writeShim("uname", "echo Linux");
  fixture.writeShim("nproc", "echo 24");

  const both = fixture.run({
    extraEnv: { TERMAL_TEST_THREADS: "6", RUST_TEST_THREADS: "2" },
    args: ["--", "--nocapture"],
  });
  assertWrapperThreads(both, "6");
  assert.ok(both.stdout.includes('STUB_ARGS=["--","--nocapture"]'), both.stdout);

  const rustOnly = fixture.run({ extraEnv: { RUST_TEST_THREADS: "5" } });
  assertWrapperThreads(rustOnly, "5");

  for (const bad of ["0", "00", "abc", "-1", "1 6"]) {
    const failed = fixture.run({ extraEnv: { TERMAL_TEST_THREADS: bad } });
    assert.equal(failed.status, 2, `expected exit 2 for TERMAL_TEST_THREADS=${bad}, stderr:\n${failed.stderr}`);
    assert.match(failed.stderr, /TERMAL_TEST_THREADS must be a positive integer/u);
  }
});

test("scripts/test-rust.sh scales default threads with CPU count and clamps 4..=12", (t) => {
  const cases = [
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
  ];
  for (const [os, nprocBody, getconfBody, numProcs, expected] of cases) {
    const fixture = createRustWrapperFixture(t);
    fixture.writeShim("uname", `echo ${os}`);
    fixture.writeShim("nproc", nprocBody);
    fixture.writeShim("getconf", getconfBody);
    fixture.writeShim("sysctl", "exit 1");
    const result = fixture.run({ extraEnv: { NUMBER_OF_PROCESSORS: numProcs } });
    assertWrapperThreads(result, expected);
  }
});

test("scripts/test-rust.sh handles Darwin low, unknown, raised, high, and unlimited FD limits deterministically", (t) => {
  const cases = [
    { soft: "256", hard: "256", expected: "4" },
    { soft: "512", hard: "512", expected: "4" },
    { soft: "fail", hard: "fail", expected: "4" },
    { soft: "1024", hard: "1024", expected: "12" },
    { soft: "2048", hard: "4096", expected: "12" },
    { soft: "unlimited", hard: "unlimited", expected: "12" },
    { soft: "256", hard: "4096", expected: "12" },
  ];
  for (const { soft, hard, expected } of cases) {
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
    const result = fixture.run({ preCommand, sourceViaUlimitMock: true });
    assertWrapperThreads(result, expected);
  }
});
