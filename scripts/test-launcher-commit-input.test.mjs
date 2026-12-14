import { sourceIdsEqual, captureCommitInputStatus as captureOwnerStatus } from "./test-launcher-input.mjs";
// Automatic launcher input selection, explicit plain/commit, and post-run
// qualification using the owner source_id and separate committed-input policy.
// Disposable Git repositories live under this worktree's .tmp/; stages are
// plain Node commands, so no product or Cargo test runs.
import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { promisify } from "node:util";
import {
  copyFileSync, cpSync, existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, realpathSync,
  writeFileSync, renameSync,
} from "node:fs";
import { dirname, isAbsolute, join, relative } from "node:path";
import { devNull } from "node:os";
import test, { after, describe } from "node:test";
import { fileURLToPath } from "node:url";
import { isolatedGitEnvironment } from "./git-environment.mjs";
import {
  commitInputSummaryLine,
  commitInputOutcome,
  commitInputStatusClean,
  createRun,
  executeRun,
  helperSupportFiles,
  summarize,
} from "./test-launcher.mjs";
import { registrationHost, withHostedRegistrationFixture } from "./test-launcher-registration-fixtures.mjs";
import { fixtureObservationPath, fixtureSourceEnvironment } from "./test-launcher-source-owner-fixture.mjs";
import { removeFixture, removeFixtureOnPass } from "./test-fixture-cleanup.mjs";

import { writeUiBootstrapFixture } from "./test-ui-bootstrap-fixtures.mjs";

const execFileAsync = promisify(execFile);
const capacity = { statfs: () => ({ bavail: 200n * 1024n ** 3n, bsize: 1n }) };
const sourceRoot = realpathSync.native(fileURLToPath(new URL("../", import.meta.url)));
const json = (path) => JSON.parse(readFileSync(path, "utf8"));
const stage = (name, source = "") => ({ name, command: process.execPath, args: ["-e", source] });
const marker = "stage-executed.marker";
const markingStage = (admin, name = "fixture", extra = "") => stage(
  name,
  `require('node:fs').appendFileSync(${JSON.stringify(join(admin, marker))}, 'x');${extra}`,
);

function fixtureEnv() {
  const env = isolatedGitEnvironment({
    ...process.env,
    // A missed fixture override must fail locally, never reach the live host.
    TERMAL_BASE_URL: "http://127.0.0.1:0",
    TERMAL_SESSION_ID: "commit-input-fixture-owner",
    TERMAL_CLI: process.execPath,
  });
  delete env.NODE_TEST_CONTEXT;
  return fixtureSourceEnvironment(env);
}

const commitInputSeeds = new Map();
const commitInputSeedRoots = [];
after(() => {
  const errors = [];
  for (const root of commitInputSeedRoots) {
    try {
      removeFixture(root);
    } catch (error) {
      errors.push(error);
    }
  }
  if (errors.length === 1) throw errors[0];
  if (errors.length > 1) throw new AggregateError(errors, "Failed to clean up commit-input seeds");
});

const execGit = async (args, cwd, env) => (await execFileAsync("git", args, {
  cwd, env, encoding: "utf8", windowsHide: true,
})).stdout;

async function initializeCommitInputRepository(root, env, files, { full, objectFormat }) {
  const git = (args) => execGit(args, root, env);
  await git(["init", "--quiet", "--template=", ...(objectFormat ? [`--object-format=${objectFormat}`] : [])]);
  for (const [key, value] of [
    ["user.name", "TermAl Test"], ["user.email", "test@example.invalid"],
    ["core.autocrlf", "false"],
    ["core.hooksPath", process.platform === "win32" ? "NUL" : "/dev/null"],
  ]) await git(["config", key, value]);
  writeFileSync(join(root, ".gitignore"), "/.tmp/\nignored-*\n");
  const uiFiles = [];
  if (full) {
    const ignored = readFileSync(join(root, ".gitignore"), "utf8");
    Object.assign(env, writeUiBootstrapFixture(root, join(root, ".git")));
    writeFileSync(join(root, ".gitignore"), `${ignored}/ui/node_modules/\n`);
    uiFiles.push("ui/package.json", "ui/package-lock.json");
  }
  writeFileSync(join(root, "tracked.txt"), "baseline\n");
  for (const [path, source] of Object.entries(files)) {
    mkdirSync(dirname(join(root, path)), { recursive: true });
    copyFileSync(source, join(root, path));
  }
  mkdirSync(join(root, ".git", "info"), { recursive: true });
  writeFileSync(join(root, ".git", "info", "exclude"), "excluded.txt\n");
  await git(["add", "--", ".gitignore", "tracked.txt", ...Object.keys(files), ...uiFiles]);
  await git(["commit", "--quiet", "--no-gpg-sign", "-m", "baseline"]);
  const head = (await git(["rev-parse", "--verify", "HEAD^{commit}"])).trim();
  const admin = (await git(["rev-parse", "--absolute-git-dir"])).trim();
  return { git, head, admin };
}

function commitInputSeed(canonical, full) {
  const key = full ? "full" : "focused";
  const existing = commitInputSeeds.get(key);
  if (existing) return existing;
  const root = mkdtempSync(join(canonical, `commit-input-seed-${key}-`));
  commitInputSeedRoots.push(root);
  const env = fixtureEnv();
  const pending = initializeCommitInputRepository(root, env, {}, { full, objectFormat: undefined })
    .then(({ head }) => ({ root, head, full }));
  commitInputSeeds.set(key, pending);
  return pending;
}

function copyCommitInputSeed(seed, root, env) {
  const entries = [
    ".gitignore", "tracked.txt", ...(seed.full ? ["ui"] : []),
    ".git/HEAD", ".git/config", ".git/index", ".git/objects", ".git/refs", ".git/info/exclude",
  ];
  for (const name of entries) {
    cpSync(join(seed.root, name), join(root, name), {
      recursive: true,
      force: false,
      errorOnExist: true,
      filter(path) {
        const entry = lstatSync(path);
        if (!entry.isFile() && !entry.isDirectory()) {
          throw new Error(`Commit-input seed contains a non-regular entry: ${path}`);
        }
        return true;
      },
    });
  }
  if (seed.full) {
    Object.assign(env, writeUiBootstrapFixture(root, join(root, ".git")));
    writeFileSync(join(root, ".gitignore"), "/.tmp/\nignored-*\n/ui/node_modules/\n");
  }
}

async function gitRepository(t, files = {}, { full = false, objectFormat } = {}) {
  const directory = join(sourceRoot, ".tmp", "launcher-commit-input-fixtures");
  mkdirSync(directory, { recursive: true });
  const canonical = realpathSync.native(directory);
  const fromSource = relative(sourceRoot, canonical);
  assert.ok(fromSource && !isAbsolute(fromSource) && !fromSource.split(/[\\/]/u).includes(".."));
  const root = mkdtempSync(join(canonical, "commit-input-"));
  removeFixtureOnPass(t, root);
  const env = fixtureEnv();
  const git = (args) => execGit(args, root, env);
  if (Object.keys(files).length === 0 && !objectFormat) {
    const seed = await commitInputSeed(canonical, full);
    copyCommitInputSeed(seed, root, env);
    return { root, env, git, head: seed.head, admin: join(root, ".git") };
  }
  const { head, admin } = await initializeCommitInputRepository(root, env, files, { full, objectFormat });
  return { root, env, git, head, admin };
}

async function hosted(t, callback, files, options) {
  const repository = await gitRepository(t, files, options);
  await withHostedRegistrationFixture(repository.root, repository.env,
    (env) => callback({ ...repository, env }));
}

const executed = (admin) => existsSync(join(admin, marker));

describe("commit-input", { concurrency: 4 }, () => {
test("a clean commit records its commit, stays clean and is eligible when stages pass", async (t) => {
  await hosted(t, async ({ root, env, head, admin }) => {
    const runDir = await createRun({ root, stages: [markingStage(admin)], input: "commit" }, env);
    assert.equal(json(join(runDir, "request.json")).input, "commit");
    const saved = json(join(runDir, "results.json"));
    assert.deepEqual(saved.input, { kind: "commit", commit: head, cleanBefore: true });
    assert.match(head, /^[0-9a-f]{40}$/u);
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "passed", result.error);
    assert.ok(executed(admin));
    assert.equal(result.input.outcome, "clean");
    assert.equal(result.input.eligible, true);
    assert.deepEqual(result.input.after, { commit: head, clean: true, paths: [] });
    assert.equal(sourceIdsEqual(result.sourceIdBefore, result.sourceIdAfter), true);
    assert.match(await summarize(runDir), new RegExp(`^input: commit ${head} clean; eligible$`, "mu"));
  });
});

test("registration, admission and completion keep the source owner's Git scope separate from the stage", async (t) => {
  await hosted(t, async ({ root, env, admin }) => {
    const sourceLog = join(admin, "source-env.jsonl");
    const stageLog = join(admin, "stage-env.json");
    const configHome = join(admin, "user-config");
    const temporaryDirectory = join(admin, "caller-temp");
    mkdirSync(configHome);
    mkdirSync(temporaryDirectory);
    const callerEnv = {
      ...env,
      SOURCE_FIXTURE_ENV_LOG: sourceLog,
      XDG_CONFIG_HOME: configHome,
      TMPDIR: temporaryDirectory,
      GIT_DIR: join(admin, "other-git-directory"),
      gIt_INDEX_FILE: join(admin, "other-index"),
      GIT_CONFIG_SYSTEM: join(admin, "other-system-config"),
    };
    const stageSource = `require('node:fs').writeFileSync(${JSON.stringify(stageLog)}, JSON.stringify({
      gitKeys: Object.keys(process.env).filter((key) => key.toUpperCase().startsWith('GIT_')).sort(),
      noSystem: process.env.GIT_CONFIG_NOSYSTEM,
      globalConfig: process.env.GIT_CONFIG_GLOBAL,
      temporaryDirectory: process.env.TMPDIR,
    }));`;
    const runDir = await createRun({ root, stages: [stage("observe-stage", stageSource)], input: "commit" }, callerEnv);
    const expectedSourceEnv = { gitKeys: [], configHome, temporaryDirectory };
    const sourceEnvironments = () => readFileSync(sourceLog, "utf8").trimEnd().split("\n").map((line) => JSON.parse(line));
    const atRegistration = sourceEnvironments();
    const result = await executeRun(runDir, callerEnv);

    assert.equal(result.state, "passed", result.error);
    assert.deepEqual(atRegistration, [expectedSourceEnv]);
    assert.deepEqual(sourceEnvironments(), [expectedSourceEnv, expectedSourceEnv, expectedSourceEnv]);
    const stageEnv = json(stageLog);
    assert.deepEqual(stageEnv.gitKeys, ["GIT_ALLOW_PROTOCOL", "GIT_ATTR_NOSYSTEM", "GIT_CONFIG_GLOBAL",
      "GIT_CONFIG_NOSYSTEM", "GIT_OPTIONAL_LOCKS", "GIT_TERMINAL_PROMPT"]);
    assert.equal(stageEnv.noSystem, "1");
    assert.equal(stageEnv.globalConfig, process.platform === "win32" ? "NUL" : devNull);
    assert.ok(isAbsolute(stageEnv.temporaryDirectory));
    assert.notEqual(stageEnv.temporaryDirectory, temporaryDirectory);
  });
});

for (const full of [false, true]) {
  test(`automatic clean ${full ? "full" : "focused"} admission is chosen before immutable registration`, async (t) => {
    const { root, env, head, admin } = await gitRepository(t, {}, { full });
    await registrationHost(async (host) => {
      let captures = 0;
      const runDir = await createRun({ root, full, stages: [markingStage(admin)], automaticInput: true,
        commitInputStatus: (...args) => { captures += 1; return captureOwnerStatus(...args); } },
        { ...env, TERMAL_BASE_URL: host.url });
      assert.equal(captures, 1, "selection retains the same complete admitted owner observation");
      const runId = json(join(runDir, "request.json")).runId;
      assert.equal(host.registrations.get(runId).request.input, "commit");
      const result = await executeRun(runDir, { ...env, TERMAL_BASE_URL: host.url }, { diskSpace: capacity });
      if (full) assert.equal(result.preflight.find((entry) => entry.name === "ui-dependencies")?.state, "passed");
      assert.equal(result.state, "passed", result.error);
      assert.equal(result.input.commit, head);
      assert.equal(result.input.eligible, true);
      assert.equal(sourceIdsEqual(result.sourceIdBefore, result.sourceIdAfter), true);
      assert.doesNotMatch(await summarize(runDir), /^gate: not eligible/mu);
      assert.ok(executed(admin));
    }, { autoAcknowledge: true });
  });
}

for (const [full, code] of [[false, 0], [true, 0], [false, 7], [true, 7]]) {
  test(`automatic ${full ? "full" : "focused"} input preserves exit ${code} when post-run admission is unavailable`, async (t) => {
    await hosted(t, async ({ root, env, head, admin }) => {
      const headPath = join(admin, "HEAD");
      const savedHead = join(admin, "fixture-saved-HEAD");
      // Keep a valid Git directory so discovery cannot fall through to this
      // fixture's parent repository. Only the requested commit is unavailable.
      const makeUnavailable = `const fs=require('node:fs');fs.copyFileSync(${JSON.stringify(headPath)}, ${JSON.stringify(savedHead)});fs.writeFileSync(${JSON.stringify(headPath)}, 'ref: refs/heads/fixture-unavailable\\n');process.exit(${code});`;
      const runDir = await createRun({ root, full, stages: [markingStage(admin, "unavailable-after", makeUnavailable)],
        automaticInput: true }, env);
      assert.equal(json(join(runDir, "request.json")).input, "commit");
      try {
        const result = await executeRun(runDir, env, { diskSpace: capacity });
        if (full) assert.equal(result.preflight.find((entry) => entry.name === "ui-dependencies")?.state, "passed");
        assert.ok(executed(admin), "the command must actually run");
        assert.equal(result.stages[0].state, code === 0 ? "passed" : "failed");
        assert.equal(result.stages[0].code, code);
        assert.equal(result.state, "failed", result.error);
        assert.equal(result.exitCode, code || 1);
        assert.equal(result.input.commit, head);
        assert.equal(result.input.outcome, undefined);
        assert.equal(result.input.eligible, false);
        assert.equal(result.input.after, undefined);
        assert.equal(result.sourceIdAfter, null);
        assert.match(result.input.unavailableReason, /post-run source_id unavailable:/u);
        assert.deepEqual(json(join(runDir, "results.json")).input, result.input);
        assert.match(await summarize(runDir), /no post-run input recorded; not eligible/u);
        assert.match(await summarize(runDir), /^gate: not eligible; not a landing gate: .+$/mu);
      } finally {
        if (existsSync(savedHead)) renameSync(savedHead, headPath);
      }
    }, {}, { full });
  });
}

test("automatic registration refusal preserves its cause and names explicit plain without downgrading", async (t) => {
  const { root, env, admin } = await gitRepository(t);
  await registrationHost(async (host) => {
    const hostEnv = { ...env, TERMAL_BASE_URL: host.url };
    let refusedDir;
    await assert.rejects(createRun({ root, stages: [markingStage(admin)], automaticInput: true,
      onRunCreated: (directory) => { refusedDir = directory; } }, hostEnv), (error) => {
      assert.match(error.message, /exact held claim is unavailable or ambiguous/u);
      assert.match(error.message, /renew the claim or name the source root again/u);
      assert.match(error.message, /--input plain/u);
      return true;
    });
    assert.equal(host.requests.length, 1, "a confirmed registration refusal never changes or retries the input kind");
    assert.equal(json(join(refusedDir, "request.json")).input, "commit");
    const refused = json(join(refusedDir, "results.json"));
    assert.match(refused.error, /exact held claim is unavailable or ambiguous/u);
    assert.ok(refused.stages.every((entry) => entry.state === "unrun"));
    assert.equal(executed(admin), false);

    // The user explicitly chooses another run; the failed committed request
    // is never rewritten or silently turned into a plain registration.
    const plainDir = await createRun({ root, input: "plain", automaticInput: true,
      stages: [markingStage(admin)] }, hostEnv);
    const request = json(join(plainDir, "request.json"));
    assert.equal(Object.hasOwn(host.registrations.get(request.runId).request, "input"), false);
    const result = await executeRun(plainDir, hostEnv);
    assert.equal(result.state, "passed", result.error);
    assert.equal(result.exitCode, 0);
    assert.equal(result.input, undefined);
    assert.ok(executed(admin));
    assert.equal(host.requests.length, 2);
    assert.notEqual(plainDir, refusedDir);
  }, { autoAcknowledge: true,
    status: (record) => json(join(record.body.runDirectory, "request.json")).input === "commit" ? 409 : 201,
    errorReason: "named run's exact held claim is unavailable or ambiguous" });
});

for (const code of [0, 7]) {
  test(`an automatic full run preserves command exit ${code} but rejects a changed input as a landing gate`, async (t) => {
    await hosted(t, async ({ root, env, admin }) => {
      const edit = `require('node:fs').writeFileSync('tracked.txt', 'changed during full');process.exit(${code});`;
      const runDir = await createRun({ root, full: true, automaticInput: true,
        stages: [markingStage(admin, "edit", edit)] }, env);
      assert.equal(json(join(runDir, "request.json")).full, true);
      const result = await executeRun(runDir, env, { diskSpace: capacity });
      assert.equal(result.preflight.find((entry) => entry.name === "ui-dependencies")?.state, "passed");
      assert.ok(executed(admin));
      assert.equal(result.stages[0].code, code);
      assert.equal(result.stages[0].state, code === 0 ? "passed" : "failed");
      assert.equal(result.state, "failed");
      assert.equal(result.exitCode, code || 1);
      assert.equal(result.input.outcome, "input_changed");
      assert.equal(result.input.eligible, false);
      assert.equal(sourceIdsEqual(result.sourceIdBefore, result.sourceIdAfter), false);
      const summary = await summarize(runDir);
      assert.match(summary, new RegExp(`^FAIL .+ exit=${code || 1}$`, "mu"));
      assert.match(summary, /^gate: not eligible; not a landing gate: /mu);
      assert.equal(result.stages[0].code, code, "source refusal cannot change the original command outcome");
    }, {}, { full: true });
  });
}

test("automatic plain reasons stay bounded on one summary line", () => {
  const reason = `fixture refused\n${"warning\r\n".repeat(10000)}`;
  const line = commitInputSummaryLine({ inputSelection: { kind: "plain", reason } });
  assert.match(line, /^input: plain; no committed-input verification: fixture refused /u);
  assert.equal(line.split(/[\r\n]/u).length, 1);
  assert.ok(line.length < 2500, "metadata and stderr cannot make the summary unbounded");
  assert.ok(line.endsWith("..."));
});

for (const [name, dirty] of [
  ["tracked", (root) => writeFileSync(join(root, "tracked.txt"), "ordinary work\n")],
  ["untracked", (root) => writeFileSync(join(root, "new.txt"), "ordinary work\n")],
]) {
  for (const code of [0, 7]) {
    test(`automatic ${name} input runs plainly and preserves command exit ${code}`, async (t) => {
      const { root, env, admin } = await gitRepository(t);
      dirty(root);
      await registrationHost(async (host) => {
        const stage = markingStage(admin);
        stage.args[1] += `; process.exit(${code})`;
        const runDir = await createRun({ root, stages: [stage], automaticInput: true },
          { ...env, TERMAL_BASE_URL: host.url });
        const request = json(join(runDir, "request.json"));
        assert.equal(Object.hasOwn(host.registrations.get(request.runId).request, "input"), false,
          "the host receives a plain request before acknowledging registration");
        const result = await executeRun(runDir, { ...env, TERMAL_BASE_URL: host.url });
        assert.ok(executed(admin));
        assert.equal(result.state, code === 0 ? "passed" : "failed", result.error);
        assert.equal(result.exitCode, code);
        assert.equal(result.stages[0].code, code);
        assert.equal(result.input, undefined, "a plain run supplies no committed-input verification record");
        assert.equal(result.inputSelection.kind, "plain");
        assert.ok(result.inputSelection.reason);
        assert.match(await summarize(runDir), /^input: plain; no committed-input verification: /mu);
        assert.equal(sourceIdsEqual(result.sourceIdBefore, result.sourceIdAfter), true, "unchanged dirty input compares as a complete value");
      }, { autoAcknowledge: true });
    });
  }
}

for (const [name, configure, reason] of [
  ["unavailable admission", () => {}, /fixture admission unavailable/u],
]) {
  test(`automatic ${name} refuses without a partial identity or a command pass`, async (t) => {
    await hosted(t, async (repository) => {
      const { root, env, admin, head } = repository;
      configure(repository);
      const runDir = await createRun({ root, stages: [markingStage(admin)], automaticInput: true,
        ...(name === "unavailable admission" ? { commitInputStatus: async () => { throw new Error("fixture admission unavailable"); } } : {}) }, env);
      assert.equal(Object.hasOwn(json(join(runDir, "request.json")), "input"), false);
      const result = await executeRun(runDir, env);
      assert.equal(executed(admin), false);
      assert.equal(result.state, "failed");
      assert.equal(result.exitCode, 1);
      assert.ok(result.stages.every((entry) => entry.state === "unrun"));
      assert.equal(result.input, undefined);
      assert.match(result.inputSelection.reason, reason);
      assert.match(await summarize(runDir), reason);
    });
  });
}

test("a source owner refusal for a SHA-256 root stops committed input before any stage", async (t) => {
  await hosted(t, async ({ root, env, git, head, admin }) => {
    assert.equal(head.length, 64);
    await git(["update-index", "--add", "--cacheinfo", `160000,${head},dep`]);
    await git(["commit", "--quiet", "--no-gpg-sign", "-m", "add gitlink"]);
    const runDir = await createRun({ root, input: "commit", stages: [markingStage(admin)] }, env);
    const refused = await executeRun(runDir, env);
    assert.equal(refused.state, "failed");
    assert.match(refused.error, /input_unavailable: Fixture owner supports SHA-1 roots only/u);
    assert.equal(refused.sourceIdBefore, null);
    assert.ok(refused.stages.every((entry) => entry.state === "unrun"));
    assert.equal(executed(admin), false);
  }, {}, { objectFormat: "sha256" });
});

test("initialized pinned clean submodules earn the existing automatic committed-input record", async (t) => {
  const dependency = await gitRepository(t);
  await hosted(t, async ({ root, env, git, admin }) => {
    await git(["-c", "protocol.file.allow=always", "submodule", "add", "--quiet", dependency.root, "dep"]);
    await git(["commit", "--quiet", "--no-gpg-sign", "-m", "pin dependency"]);
    assert.equal(await git(["status", "--porcelain=v1", "--ignore-submodules=none"]), "");
    const runDir = await createRun({ root, automaticInput: true, stages: [markingStage(admin)] }, env);
    assert.equal(json(join(runDir, "request.json")).input, "commit");
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "passed", result.error);
    assert.ok(executed(admin));
    assert.equal(result.input.outcome, "clean");
    assert.equal(result.input.eligible, true);
    assert.equal(sourceIdsEqual(result.sourceIdBefore, result.sourceIdAfter), true);
    assert.match(await summarize(runDir), /^input: commit [0-9a-f]+ clean; eligible$/mu);
  });
});

for (const change of ["tracked", "untracked", "off-pin", "uninitialized"]) {
  test(`submodule ${change} refuses explicit commit before a stage starts`, async (t) => {
    const dependency = await gitRepository(t);
    await hosted(t, async ({ root, env, git, admin }) => {
      await git(["-c", "protocol.file.allow=always", "submodule", "add", "--quiet", dependency.root, "dep"]);
      await git(["commit", "--quiet", "--no-gpg-sign", "-m", "pin dependency"]);
      const child = join(root, "dep");
      const childGit = (args) => execGit(args, child, env);
      if (change === "tracked") writeFileSync(join(child, "tracked.txt"), "dirty child\n");
      if (change === "untracked") writeFileSync(join(child, "new.txt"), "new child file\n");
      if (change === "off-pin") {
        await childGit(["-c", "user.name=Fixture", "-c", "user.email=test@example.invalid", "commit", "--quiet", "--allow-empty", "-m", "off pin"]);
      }
      if (change === "uninitialized") {
        await git(["submodule", "deinit", "--force", "--", "dep"]);
        assert.match(await git(["submodule", "status", "--", "dep"]), /^-/u);
        writeFileSync(fixtureObservationPath(admin), JSON.stringify({ refusal: "Fixture dependency is uninitialized" }));
      }
      const runDir = await createRun({ root, input: "commit", stages: [markingStage(admin)] }, env);
      const result = await executeRun(runDir, env);
      assert.equal(result.state, "failed", change);
      assert.ok(result.stages.every((entry) => entry.state === "unrun"));
      assert.equal(executed(admin), false);
      const reason = change === "uninitialized" ? /input_unavailable: Fixture dependency is uninitialized/u
        : /path\(s\) reported by git status/u;
      assert.match(result.error, reason);
    });
  });
}

  test("a nested pinned submodule is admitted and nested dirt is rejected", async (t) => {
    const dependency = await gitRepository(t);
    await hosted(t, async ({ root, env, git, admin }) => {
      await git(["-c", "core.autocrlf=false", "-c", "protocol.file.allow=always", "submodule", "add", "--quiet", dependency.root, "dep"]);
      await git(["commit", "--quiet", "-m", "pin child"]);
      const child = join(root, "dep");
      const childGit = (args) => execGit(args, child, env);
        await childGit(["-c", "core.autocrlf=false", "-c", "protocol.file.allow=always", "submodule", "add", "--quiet", dependency.root, "nested"]);
        await childGit(["-c", "user.name=Fixture", "-c", "user.email=test@example.invalid", "commit", "--quiet", "-am", "nested pin"]);
        await git(["add", "--", "dep"]);
        await git(["commit", "--quiet", "-m", "pin nested parent"]);
      const runDir = await createRun({ root, input: "commit", stages: [markingStage(admin)] }, env);
      const result = await executeRun(runDir, env);
      assert.equal(result.state, "passed", result.error);
      assert.equal(result.input.eligible, true);
      assert.equal(executed(admin), true);
        writeFileSync(join(child, "nested", "tracked.txt"), "nested dirt\n");
        await childGit(["config", "diff.ignoreSubmodules", "all"]);
        assert.equal(commitInputStatusClean(await captureOwnerStatus(root, env)), false);
    });
  });

test("a child's local status setting cannot hide untracked input", async (t) => {
  const dependency = await gitRepository(t);
  await hosted(t, async ({ root, env, git, admin }) => {
    await git(["-c", "protocol.file.allow=always", "submodule", "add", "--quiet", dependency.root, "dep"]);
    await git(["commit", "--quiet", "--no-gpg-sign", "-m", "pin dependency"]);
    await execGit(["config", "status.showUntrackedFiles", "no"], join(root, "dep"), env);
    writeFileSync(join(root, "dep", "new.txt"), "untracked child input\n");
    assert.equal(await git(["status", "--porcelain=v1", "--untracked-files=all", "--ignore-submodules=none"]), "",
      "the root's command-line untracked option does not override child configuration");
    const runDir = await createRun({ root, input: "commit", stages: [markingStage(admin)] }, env);
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "failed");
    assert.equal(executed(admin), false);
  });
});

for (const boundary of ["before execution", "after exit 0", "after exit 7"]) {
  test(`an unavailable owner ${boundary} preserves the exact launcher outcome`, async (t) => {
    await hosted(t, async ({ root, env, admin }) => {
      const observation = fixtureObservationPath(admin);
      const refusal = JSON.stringify({ refusal: "Fixture source was unavailable at the boundary" });
      const code = boundary === "after exit 7" ? 7 : 0;
      const beforeExecution = boundary === "before execution";
      const reply = `require('node:fs').writeFileSync(${JSON.stringify(observation)}, ${JSON.stringify(refusal)});`;
      const runDir = await createRun({ root, input: "commit", stages: [markingStage(admin, "boundary",
        beforeExecution ? "" : `${reply}process.exit(${code});`)] }, env);
      const request = json(join(runDir, "request.json"));
      if (beforeExecution) writeFileSync(observation, refusal);
      const result = await executeRun(runDir, env);
      assert.equal(result.state, "failed");
      assert.equal(result.input.eligible, false);
      assert.equal(executed(admin), !beforeExecution);
      assert.equal(result.sourceIdAfter, null);
      if (beforeExecution) {
        assert.match(result.error, /input_unavailable: Fixture source was unavailable at the boundary/u);
        assert.ok(result.stages.every((entry) => entry.state === "unrun"));
      } else {
        assert.deepEqual(result.sourceIdBefore, request.sourceId);
        assert.equal(result.exitCode, code || 1);
        assert.equal(result.stages[0].state, code ? "failed" : "passed");
        assert.equal(result.stages[0].code, code);
        assert.equal(result.input.outcome, undefined);
        assert.equal(result.input.after, undefined);
        assert.match(result.input.unavailableReason, /input_unavailable: Fixture source was unavailable at the boundary/u);
      }
    });
  });
}

test("a child dirtied by an actual stage preserves its exit but loses committed eligibility", async (t) => {
  const dependency = await gitRepository(t);
  await hosted(t, async ({ root, env, git, admin }) => {
    await git(["-c", "protocol.file.allow=always", "submodule", "add", "--quiet", dependency.root, "dep"]);
    await git(["commit", "--quiet", "--no-gpg-sign", "-m", "pin dependency"]);
    // Even a repository-level ignore=all must not conceal child dirt.
    await git(["config", "submodule.dep.ignore", "all"]);
    const runDir = await createRun({ root, automaticInput: true, stages: [markingStage(admin, "dirty-child",
      `require('node:fs').writeFileSync(${JSON.stringify(join(root, "dep", "new.txt"))}, 'child debris');`)] }, env);
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "failed");
    assert.equal(result.exitCode, 1);
    assert.equal(result.stages[0].code, 0);
    assert.equal(result.input.outcome, "input_changed");
    assert.equal(result.input.eligible, false);
    assert.equal(result.input.after.clean, false);
    assert.equal(result.input.after.paths[0].path, "dep");
    assert.match(await summarize(runDir), /^gate: not eligible; not a landing gate:/mu);
  });
});

test("automatic fallback does not bypass plain's readable HEAD precondition", async (t) => {
  await hosted(t, async ({ root, env, git, admin }) => {
    const original = (await git(["symbolic-ref", "HEAD"])).trim();
    await git(["symbolic-ref", "HEAD", "refs/heads/unborn-fixture"]);
    try {
      const runDir = await createRun({ root, automaticInput: true, stages: [markingStage(admin)] }, env);
      assert.equal(Object.hasOwn(json(join(runDir, "request.json")), "input"), false);
      const result = await executeRun(runDir, env);
      assert.equal(result.state, "failed");
      assert.match(result.error, /committed input unavailable.*input_unavailable/u);
      assert.equal(executed(admin), false);
      assert.ok(result.stages.every((entry) => entry.state === "unrun"));
    } finally {
      await git(["symbolic-ref", "HEAD", original]);
    }
  });
});

test("an automatic plain run compares the full post-run source_id", async (t) => {
  await hosted(t, async ({ root, env, git, admin }) => {
    writeFileSync(join(root, "tracked.txt"), "dirty before\n");
    const commit = (await git(["rev-parse", "HEAD"])).trim();
    const tree = (await git(["rev-parse", "HEAD^{tree}"])).trim();
    const closingObservation = {
      version: 1, status: "not_clean", source: `git-commit:${commit}`, tree,
      entries: [{ status: " M", path: "tracked.txt" }], refusal: null,
      source_id: { commit, tree, git_delta: { sha256: "2".repeat(64), dirty: true, gitlinks: [] } },
    };
    const edit = [
      "const { writeFileSync } = require('node:fs');",
      "writeFileSync('tracked.txt', 'changed during');",
      `writeFileSync(${JSON.stringify(fixtureObservationPath(admin))}, ${JSON.stringify(JSON.stringify(closingObservation))});`,
    ].join("\n");
    const runDir = await createRun({ root, stages: [markingStage(admin, "edit", edit)], automaticInput: true }, env);
    const result = await executeRun(runDir, env);
    assert.ok(executed(admin));
    assert.equal(result.stages[0].state, "passed");
    assert.equal(result.stages[0].code, 0);
    assert.equal(result.state, "failed");
    assert.match(result.error, /source_id changed during execution/u);
    assert.equal(result.input, undefined);
  });
});

for (const [name, dirty, expected] of [
  ["a tracked edit", (root) => writeFileSync(join(root, "tracked.txt"), "edited\n"), { status: " M", path: "tracked.txt" }],
  ["an untracked file", (root) => writeFileSync(join(root, "new.txt"), "new\n"), { status: "??", path: "new.txt" }],
]) {
  test(`a checkout dirty with ${name} before the run is refused and no stage runs`, async (t) => {
    await hosted(t, async ({ root, env, admin }) => {
      dirty(root);
      const runDir = await createRun({ root, stages: [markingStage(admin)], input: "commit" }, env);
      const refused = json(join(runDir, "results.json"));
      assert.equal(refused.state, "failed");
      assert.equal(refused.exitCode, 1);
      assert.deepEqual(refused.input, { kind: "commit", cleanBefore: false, dirtyPaths: [expected] });
      assert.match(refused.error, /not clean before the run.*no stage ran/u);
      const result = await executeRun(runDir, env);
      assert.equal(result.state, "failed");
      assert.notEqual(result.exitCode, 0);
      assert.ok(result.stages.every((entry) => entry.state === "unrun"));
      assert.equal(executed(admin), false);
      assert.match(await summarize(runDir), /^input: refused, not clean before the run: 1 path\(s\)$/mu);
    });
  });
}

test("a path the repository's .gitignore ignores before the run leaves the checkout clean", async (t) => {
  await hosted(t, async ({ root, env, head, admin }) => {
    writeFileSync(join(root, "ignored-before.log"), "ignored\n");
    const runDir = await createRun({ root, stages: [markingStage(admin)], input: "commit" }, env);
    assert.deepEqual(json(join(runDir, "results.json")).input, { kind: "commit", commit: head, cleanBefore: true });
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "passed", result.error);
    assert.equal(result.input.outcome, "clean");
    assert.equal(result.input.eligible, true);
  });
});

test("a path only .git/info/exclude hides before the run leaves the checkout clean", async (t) => {
  await hosted(t, async ({ root, env, head, admin }) => {
    writeFileSync(join(root, "excluded.txt"), "excluded\n");
    const runDir = await createRun({ root, stages: [markingStage(admin)], input: "commit" }, env);
    assert.deepEqual(json(join(runDir, "results.json")).input, { kind: "commit", commit: head, cleanBefore: true });
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "passed", result.error);
    assert.equal(result.input.outcome, "clean");
    assert.equal(result.input.eligible, true);
  });
});

test("an inconsistent compact gitlink is refused at source admission", async (t) => {
  await hosted(t, async ({ root, env, head, git, admin }) => {
    const tree = (await git(["rev-parse", "HEAD^{tree}"])).trim();
    writeFileSync(fixtureObservationPath(admin), JSON.stringify({
      version: 1, status: "not_clean", source: `git-commit:${head}`, tree,
      entries: [{ status: " M", path: "dep" }], refusal: null,
      source_id: { commit: head, tree, git_delta: {
        sha256: "1".repeat(64), dirty: true,
        gitlinks: [{ path: "dep", head_pin: head, index_pin: head, checkout_head: null }],
      } },
    }));
    const runDir = await createRun({ root, input: "commit", stages: [markingStage(admin)] }, env);
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "failed");
    assert.equal(result.sourceIdBefore, null);
    assert.match(result.error, /owner returned an inconsistent source_id/u);
    assert.equal(result.stages[0].state, "unrun");
    assert.equal(executed(admin), false);
  });
});

test("a closing observation of another root cannot become the run's after source", async (t) => {
  const other = await gitRepository(t);
  await hosted(t, async ({ root, env, head, git, admin }) => {
    const tree = (await git(["rev-parse", "HEAD^{tree}"])).trim();
    const closingObservation = JSON.stringify({
      version: 1, status: "clean", root: other.root, source: `git-commit:${head}`, tree,
      entries: [], refusal: null, source_id: { commit: head, tree,
        git_delta: { sha256: "0".repeat(64), dirty: false, gitlinks: [] } },
    });
    const reply = `require('node:fs').writeFileSync(${JSON.stringify(fixtureObservationPath(admin))}, ${JSON.stringify(closingObservation)});`;
    const runDir = await createRun({ root, input: "commit", stages: [markingStage(admin, "finish", reply)] }, env);
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "failed");
    assert.equal(result.stages[0].code, 0);
    assert.equal(result.stages[0].state, "passed");
    assert.equal(result.sourceIdAfter, null);
    assert.equal(result.input.eligible, false);
    assert.equal(result.input.after, undefined);
    assert.match(result.input.unavailableReason, /owner .*root/u);
  });
});

test("an unavailable owner before admission publishes a refusal without starting a stage", async (t) => {
  await hosted(t, async ({ root, env, admin }) => {
    writeFileSync(fixtureObservationPath(admin), JSON.stringify({ refusal: "Fixture source could not be observed" }));
    const runDir = await createRun({ root, stages: [markingStage(admin)], input: "commit" }, env);
    const refused = json(join(runDir, "results.json"));
    assert.equal(refused.state, "failed");
    assert.equal(refused.input, undefined);
    assert.equal(refused.sourceIdBefore, null);
    assert.match(refused.error, /input_unavailable: Fixture source could not be observed/u);
    const result = await executeRun(runDir, env);
    assert.ok(result.stages.every((entry) => entry.state === "unrun"));
    assert.equal(executed(admin), false);
    assert.match(await summarize(runDir), /^input: unknown; source_id;/mu);
  });
});

test("an edit after admitted capture is refused before any stage", async (t) => {
  await hosted(t, async ({ root, env, admin }) => {
    let calls = 0;
    const commitInputStatus = async (...args) => {
      calls += 1;
      const observed = await captureOwnerStatus(...args);
      writeFileSync(join(root, "tracked.txt"), "edited after admission\n");
      return observed;
    };
    const runDir = await createRun(
      { root, stages: [markingStage(admin)], input: "commit", commitInputStatus }, env);
    assert.equal(calls, 1);
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "failed");
    assert.match(result.error, /source_id changed before execution/u);
    assert.ok(result.stages.every((entry) => entry.state === "unrun"));
    assert.equal(executed(admin), false);
    writeFileSync(join(root, "tracked.txt"), "baseline\n");
    assert.equal(json(join(runDir, "results.json")).state, "failed", "later source restoration cannot rewrite the original refusal");
  });
});

test("a stage that leaves a new untracked file changes source input without a debris exception", async (t) => {
  await hosted(t, async ({ root, env, head, admin }) => {
    const runDir = await createRun({ root, input: "commit", stages: [markingStage(admin, "fixture",
      "require('node:fs').writeFileSync('debris.txt', 'left behind'); require('node:fs').writeFileSync('ignored-debris.log', 'ignored');")] }, env);
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "failed");
    assert.equal(result.stages[0].state, "passed");
    assert.equal(result.stages[0].code, 0);
    assert.match(result.error, /source_id changed during execution/u);
    assert.equal(sourceIdsEqual(result.sourceIdBefore, result.sourceIdAfter), false);
    assert.equal(result.input.outcome, "input_changed");
    assert.equal("disposition" in result.input, false);
    assert.equal(result.input.eligible, false);
    assert.deepEqual(result.input.after, { commit: head, clean: false, paths: [{ status: "??", path: "debris.txt" }] });
    assert.deepEqual(json(join(runDir, "results.json")).input, result.input);
    assert.match(await summarize(runDir),
      new RegExp(`^input: commit ${head} input changed; not eligible$`, "mu"));
  });
});

test("a stage that edits a tracked file changes the input, keeps stage results and is not eligible", async (t) => {
  await hosted(t, async ({ root, env, head, admin }) => {
    const runDir = await createRun({ root, input: "commit", stages: [
      markingStage(admin, "edits", "require('node:fs').writeFileSync('tracked.txt', 'changed during execution\\n');"),
      stage("second"),
    ] }, env);
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "failed");
    assert.deepEqual(result.stages.map(({ state }) => state), ["passed", "passed"]);
    assert.match(result.error, /source_id changed during execution/u);
    assert.equal(result.input.outcome, "input_changed");
    assert.equal(result.input.eligible, false);
    assert.equal("disposition" in result.input, false);
    assert.deepEqual(result.input.after.paths, [{ status: " M", path: "tracked.txt" }]);
    assert.match(await summarize(runDir), new RegExp(`^input: commit ${head} input changed; not eligible$`, "mu"));
  });
});

test("a stage that commits moves HEAD and changes the input", async (t) => {
  await hosted(t, async ({ root, env, head }) => {
    const runDir = await createRun({ root, input: "commit", stages: [stage("commits", [
      "const { execFileSync } = require('node:child_process');",
      "require('node:fs').writeFileSync('tracked.txt', 'committed during execution\\n');",
      "execFileSync('git', ['commit', '--quiet', '--no-gpg-sign', '-am', 'during']);",
    ].join("\n"))] }, env);
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "failed");
    assert.equal(result.input.outcome, "input_changed");
    assert.notEqual(result.input.after.commit, head);
    assert.equal(result.input.after.clean, true);
    assert.equal(result.input.eligible, false);
  });
});

test("a failing stage on a clean commit is clean but not eligible", async (t) => {
  await hosted(t, async ({ root, env }) => {
    const runDir = await createRun({ root, input: "commit", stages: [stage("fails", "process.exit(7)")] }, env);
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "failed");
    assert.equal(result.exitCode, 7);
    assert.equal(result.input.outcome, "clean");
    assert.equal(result.input.eligible, false);
  });
});

test("an unchanged dirty source qualifies but later source changes refuse a plain run", async (t) => {
  await hosted(t, async ({ root, env }) => {
    writeFileSync(join(root, "new.txt"), "untracked inputs belong to the staged lane\n");
    const runDir = await createRun({ root, stages: [stage(
      "changes-source",
      "require('node:fs').writeFileSync('tracked.txt', 'changed during execution\\n')",
    )] }, env);
    assert.equal("input" in json(join(runDir, "request.json")), false);
    const result = await executeRun(runDir, env);
    assert.equal(result.state, "failed");
    assert.match(result.error, /source_id changed during execution/u);
    assert.equal(result.input, undefined);
    assert.match(await summarize(runDir), /^input: mismatch; source_id;/mu);
  });
});

test("status entries and outcomes classify renames, staged additions and debris", async (t) => {
  const { root, env, git, head } = await gitRepository(t);
  await git(["mv", "tracked.txt", "renamed.txt"]);
  writeFileSync(join(root, "added.txt"), "added\n");
  await git(["add", "--", "added.txt"]);
  writeFileSync(join(root, "loose.txt"), "loose\n");
  const status = await captureOwnerStatus(root, env);
  assert.equal(status.commit, head);
  assert.deepEqual(status.entries.sort((left, right) => left.path.localeCompare(right.path)), [
    { status: "A ", path: "added.txt" },
    { status: "??", path: "loose.txt" },
    { status: "R ", path: "renamed.txt", origin: "tracked.txt" },
  ]);
  assert.equal(commitInputOutcome(head, status), "input_changed");
  assert.equal(commitInputOutcome(head, { commit: head, entries: [{ status: "??", path: "x" }] }),
    "input_changed");
  assert.equal(commitInputOutcome(head, { commit: head, entries: [] }), "clean");
  assert.equal(commitInputOutcome(head, { commit: "0".repeat(40), entries: [] }), "input_changed");
  assert.equal(commitInputOutcome(head, {
    commit: head, entries: [], skipped: [{ tag: "S", path: "tracked.txt" }],
  }), "input_changed");
});

// The command line selects before registration. Explicit `--input commit`
// stays strict; other `--input` values are refused before a run exists.
test("the command line selects automatically, preserves strict --input commit and refuses other values", async (t) => {
  const files = Object.fromEntries(helperSupportFiles.map((path) => [path, join(sourceRoot, path)]));
  const { root, env, git, admin } = await gitRepository(t, files);
  const cli = (args, hostEnv) => new Promise((resolve, reject) => {
    const child = spawn(process.execPath, [join(root, "scripts", "test-launcher.mjs"), ...args],
      { cwd: root, env: hostEnv, windowsHide: true, stdio: ["ignore", "pipe", "pipe"] });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (chunk) => { stdout += chunk; });
    child.stderr.on("data", (chunk) => { stderr += chunk; });
    child.once("error", reject);
    child.once("close", (code) => resolve({ code, stdout, stderr }));
  });
  const invalid = await cli(["focused", "--input", "staged", "--", process.execPath, "-e", ""], env);
  assert.equal(invalid.code, 1);
  assert.match(invalid.stderr, /invalid option: --input/u);
  assert.equal(existsSync(join(admin, "review-runs")), false);
  await registrationHost(async (host) => {
    const hostEnv = { ...env, TERMAL_BASE_URL: host.url };
    const head = (await git(["rev-parse", "HEAD"])).trim();
    const passed = await cli(["focused", "--input", "commit", "--", process.execPath, "-e", ""], hostEnv);
    assert.equal(passed.code, 0, `${passed.stdout}\n${passed.stderr}`);
    const runDir = /^RUN (.+)$/mu.exec(passed.stdout)[1].trim();
    assert.equal(json(join(runDir, "request.json")).input, "commit");
    assert.match(passed.stdout, new RegExp(`^input: commit ${head} clean; eligible$`, "mu"));

    const automatic = await cli(["focused", "--", process.execPath, "-e", ""], hostEnv);
    assert.equal(automatic.code, 0, `${automatic.stdout}\n${automatic.stderr}`);
    const automaticDir = /^RUN (.+)$/mu.exec(automatic.stdout)[1].trim();
    const automaticRequest = json(join(automaticDir, "request.json"));
    assert.equal(host.registrations.get(automaticRequest.runId).request.input, "commit");
    assert.equal(json(join(automaticDir, "results.json")).input.eligible, true);

    const plainClean = await cli(["focused", "--input", "plain", "--", process.execPath,
      "-e", markingStage(admin).args[1]], hostEnv);
    assert.equal(plainClean.code, 0, `${plainClean.stdout}\n${plainClean.stderr}`);
    const plainCleanDir = /^RUN (.+)$/mu.exec(plainClean.stdout)[1].trim();
    const plainCleanRequest = json(join(plainCleanDir, "request.json"));
    assert.equal(Object.hasOwn(host.registrations.get(plainCleanRequest.runId).request, "input"), false);
    assert.equal(json(join(plainCleanDir, "results.json")).input, undefined);
    assert.ok(executed(admin), "the explicit plain command must execute on a clean checkout");
    assert.match(plainClean.stdout, /^input: plain; no committed-input verification: explicit --input plain$/mu);

    writeFileSync(join(root, "tracked.txt"), "dirty before the run\n");
    for (const code of [0, 9]) {
      const plain = await cli(["focused", "--", process.execPath, "-e", `process.exit(${code})`], hostEnv);
      assert.equal(plain.code, code, `${plain.stdout}\n${plain.stderr}`);
      const plainDir = /^RUN (.+)$/mu.exec(plain.stdout)[1].trim();
      const plainRequest = json(join(plainDir, "request.json"));
      assert.equal(Object.hasOwn(host.registrations.get(plainRequest.runId).request, "input"), false);
      const plainResult = json(join(plainDir, "results.json"));
      assert.equal(plainResult.stages[0].code, code);
      assert.equal(plainResult.input, undefined);
      assert.match(plain.stdout, /^input: plain; no committed-input verification: 1 path\(s\) reported by git status$/mu);
    }
    const refused = await cli(["focused", "--input", "commit", "--", process.execPath, "-e", ""], hostEnv);
    assert.equal(refused.code, 1, `${refused.stdout}\n${refused.stderr}`);
    assert.match(refused.stdout, /^input: refused, not clean before the run: 1 path\(s\)$/mu);
  }, { autoAcknowledge: true });
});
});
