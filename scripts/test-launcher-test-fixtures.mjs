// Shared test-only fixtures for the test-launcher Node test suites.
// Owns isolated temporary repositories, immutable repository byte seeds,
// and refcounted in-process capacity overrides; never changes product behavior.
import fs, {
  chmodSync,
  copyFileSync,
  cpSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  writeFileSync,
} from "node:fs";
import { execFileSync } from "node:child_process";
import { isAbsolute, join } from "node:path";
import { after } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import { isolatedGitEnvironment } from "./git-environment.mjs";
import { removeFixture, removeFixtureOnPass } from "./test-fixture-cleanup.mjs";
import { withHostedRegistrationFixture } from "./test-launcher-registration-fixtures.mjs";
import { testTempDirectory } from "./test-temp-root.mjs";
import { writeUiBootstrapFixture } from "./test-ui-bootstrap-fixtures.mjs";

export const fixtureEnv = {
  ...process.env,
  // A missed fixture override must fail locally, never reach the live host.
  TERMAL_BASE_URL: "http://127.0.0.1:0",
  TERMAL_SESSION_ID: "fixture-owner",
  TERMAL_CLI: process.execPath,
};

export const launcherScript = fileURLToPath(new URL("./test-launcher.mjs", import.meta.url));
export const projectRoot = fileURLToPath(new URL("../", import.meta.url));

// Private launcher copies must include its complete runtime dependency
// closure, including the native helpers selected only when a stage executes.
export const copiedLauncherFiles = Object.freeze([
  "test-launcher.mjs", "test-launcher-source.mjs", "test-launcher-input.mjs",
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

export const stage = (name, source = "") => ({
  name,
  command: process.execPath,
  args: ["-e", source],
});

export const json = (path) => JSON.parse(readFileSync(path, "utf8"));
export const logPath = (runDir, entry) => (isAbsolute(entry.log) ? entry.log : join(runDir, entry.log));
export const GiB = 1024n ** 3n;
export const capacity = (bytes) => ({ bavail: bytes, bsize: 1n });

// The native capacity reader, captured before any fixture overrides it, so the
// native smoke test can tell a leaked fixture override from a real measurement.
export const nativeStatfsSync = fs.statfsSync;
let statfsOverrideDepth = 0;

// Refcounted override safe under both serial and concurrent tests in one file:
// fs.statfsSync is restored to nativeStatfsSync whenever no repository() runs,
// including when Node cancels or tears down a hung test before settlement.
async function withFixtureStatfs(t, callback) {
  if (statfsOverrideDepth === 0) {
    fs.statfsSync = () => capacity(200n * GiB);
  }
  statfsOverrideDepth += 1;
  let released = false;
  const release = () => {
    if (released) return;
    released = true;
    t?.signal?.removeEventListener("abort", release);
    statfsOverrideDepth -= 1;
    if (statfsOverrideDepth === 0) {
      fs.statfsSync = nativeStatfsSync;
    }
  };
  t?.signal?.addEventListener("abort", release, { once: true });
  t?.after?.(release);
  try {
    return await callback();
  } finally {
    release();
  }
}

// Only isolated fixture processes get this filesystem observation. The outer
// maintained gate reads real capacity; there is no supported override flag.
export function writeDiskCapacityFixture(root, bytes = 200n * GiB) {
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
export const ownerAliveSource = (owner = String(process.pid)) => [
  `const owner = ${owner};`,
  "const ownerAlive = () => { try { process.kill(owner, 0); return true; } catch (error) { return error.code !== 'ESRCH'; } };",
];

export const untilFileExistsSource = (path, owner) => [
  "const fs = require('node:fs');",
  ...ownerAliveSource(owner),
  `while (!fs.existsSync(${JSON.stringify(path)})) {`,
  "  if (!ownerAlive()) process.exit(4);",
  "  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 10);",
  "}",
].join("\n");

// A stage that appends `text` to the file at `path` once no other process
// refuses the write. On Windows another process (a scanner) can briefly hold
// a file that was just written or run, open without write sharing, and an
// append then fails with EBUSY. One attempt would expect that holder to be
// gone at the moment the stage opens the file. The stage waits for it
// instead, as a barrier stage waits for its file: its first refusal is one
// line on stdout, and its owner being gone is its only other exit. Only a
// refused open is waited on: any other error, and EBUSY from the write
// itself, ends the stage at once.
export const appendWhenReleasedSource = (path, text, owner) => [
  "const fs = require('node:fs');",
  ...ownerAliveSource(owner),
  "for (let refused = false; ; refused = true) {",
  `  try { fs.appendFileSync(${JSON.stringify(path)}, ${JSON.stringify(text)}); break; }`,
  "  catch (error) {",
  "    if (error.code !== 'EBUSY' || error.syscall !== 'open') throw error;",
  "    if (!refused) console.log('held: another process has the file open without write sharing');",
  "    if (!ownerAlive()) process.exit(4);",
  "    Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 10);",
  "  }",
  "}",
].join("\n");

export const processGone = (pid) => {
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
export async function workerExit(detached) {
  const open = setInterval(() => {}, 60_000);
  try {
    return await detached.completion;
  } finally {
    clearInterval(open);
  }
}

// Writes a fixture-owned stand-in for a toolchain executable that runs this
// Node. Windows gets a copy of node.exe, which is self-contained. Elsewhere a
// copied binary may not start: Homebrew's macOS node loads libnode through an
// @rpath relative to its own location, which a copy elsewhere cannot find. A
// one-line exec script stays fixture-owned and never links or modifies the
// installed Node binary.
export function writeNodeStandIn(path) {
  if (process.platform === "win32") {
    copyFileSync(process.execPath, path);
    return;
  }
  writeFileSync(path, `#!/bin/sh\nexec '${process.execPath.replaceAll("'", "'\\''")}' "$@"\n`);
  chmodSync(path, 0o755);
}

// The seed is never handed to a test. Only its committed files and independent
// Git storage are copied; each test creates its own runtime metadata below.
let repositorySeed;
let repositorySeedError;
let sourceMetadataSeed;
let sourceMetadataSeedError;
after(() => {
  if (repositorySeed) removeFixture(repositorySeed);
  if (sourceMetadataSeed) removeFixture(sourceMetadataSeed);
});

export function repositorySeedRoot() {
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

export function initializeRepositorySeed(root, sourceEnv = fixtureEnv) {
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

export function copyRepositorySeed(root) {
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

export async function repository(t, callback, sourceEnv = fixtureEnv, directory = testTempDirectory()) {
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
  env.NODE_OPTIONS = `${env.NODE_OPTIONS ?? ""} --import=${writeDiskCapacityFixture(root)}`.trim();
  await withFixtureStatfs(t, () =>
    withHostedRegistrationFixture(root, env, (hostedEnv) => callback(root, hostedEnv)));
}

export function sourceMetadataSeedRoot() {
  if (sourceMetadataSeedError) throw sourceMetadataSeedError;
  if (sourceMetadataSeed) return sourceMetadataSeed;
  const directory = join(projectRoot, ".tmp");
  mkdirSync(directory, { recursive: true });
  sourceMetadataSeed = mkdtempSync(join(directory, "launcher-source-seed-"));
  try {
    copyRepositorySeed(sourceMetadataSeed);
    const env = isolatedGitEnvironment(fixtureEnv);
    mkdirSync(join(sourceMetadataSeed, "scripts"));
    copyFileSync(launcherScript, join(sourceMetadataSeed, "scripts", "test-launcher.mjs"));
    for (const args of [
      ["add", "scripts/test-launcher.mjs"],
      ["commit", "--quiet", "--no-gpg-sign", "-m", "launcher source fixture"],
    ]) {
      execFileSync("git", args, { cwd: sourceMetadataSeed, env, windowsHide: true });
    }
  } catch (error) {
    sourceMetadataSeedError = error;
    throw error;
  }
  return sourceMetadataSeed;
}

export function copySourceMetadataSeed(root) {
  const seed = sourceMetadataSeedRoot();
  for (const name of ["tracked.txt", ".gitignore", "ui", "scripts", ".git/HEAD", ".git/config",
    ".git/index", ".git/objects", ".git/refs"]) {
    cpSync(join(seed, name), join(root, name), {
      recursive: true,
      force: false,
      errorOnExist: true,
      filter(path) {
        const entry = lstatSync(path);
        if (!entry.isFile() && !entry.isDirectory()) {
          throw new Error(`Source metadata seed contains a non-regular entry: ${path}`);
        }
        return true;
      },
    });
  }
}

export async function sourceMetadataRepository(t, callback) {
  const root = mkdtempSync(join(testTempDirectory(), "launcher-fixture-"));
  removeFixtureOnPass(t, root);
  copySourceMetadataSeed(root);
  const env = isolatedGitEnvironment(fixtureEnv);
  Object.assign(env, writeUiBootstrapFixture(root, join(root, ".git")));
  env.NODE_OPTIONS = `${env.NODE_OPTIONS ?? ""} --import=${writeDiskCapacityFixture(root)}`.trim();
  await withFixtureStatfs(t, () =>
    withHostedRegistrationFixture(root, env, (hostedEnv) => callback(root, hostedEnv)));
}

export async function isolatedDetachedRepository(t, callback) {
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
