// Exercises the shared test-launcher contract without running product gates.
import assert from "node:assert/strict";
import childProcess, { execFile, execFileSync, spawn } from "node:child_process";
import { promisify } from "node:util";
import { createHash, randomBytes } from "node:crypto";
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

describe("launcher-core", { concurrency: 4 }, () => {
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
      await promisify(execFile)(env.TERMAL_TEST_CARGO?.trim() || "cargo", ["generate-lockfile", "--offline"],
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

const LIBTEST_FAILED_LOG =
  "test tests::sample_failure ... FAILED\n\n" +
  "test result: FAILED. 10 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.12s\n\n" +
  "error: test failed, to rerun pass `--bin termal`\n";

// In-process UI setup stand-in for scripted full-launcher scenarios so stage
// outcome tests do not spawn npm/owner subprocesses for unrelated preflight.
const inProcessUiSetup = {
  npmCli: () => "npm-standin.js",
  run: async (_command, _args, options) => {
    for (const rel of ["node_modules/typescript/bin/tsc", "node_modules/vitest/vitest.mjs"]) {
      const target = join(options.cwd, rel);
      mkdirSync(dirname(target), { recursive: true });
      writeFileSync(target, "// stand-in\n");
    }
    writeFileSync(options.log, "in-process ui setup\n");
    return {
      code: 0,
      signal: null,
      pid: null,
      interrupted: false,
      cleanup: { state: "reaped", trigger: "command-exit", pids: [] },
    };
  },
};

test("full gate continues after completed rust-tests failure through vitest and still ends FAIL without passing credit", async (t) => {
  await repository(t, async (root, env) => {
    const executed = [];
    const stages = [
      stage("fmt"),
      stage("cargo-check"),
      stage("typescript"),
      stage("node-helper-tests"),
      stage("rust-tests"),
      stage("vitest"),
    ];
    const runDir = await createRun({ root, full: true, input: "commit", stages }, env);
    const controller = new AbortController();
    const key = randomBytes(32).toString("hex");
    const result = await executeRun(runDir, env, {
      cancellationController: controller,
      cancellationKey: key,
      uiSetup: inProcessUiSetup,
      ownedCommand: async (_command, _args, options) => {
        const name = basename(options.log, ".log");
        executed.push(name);
        writeFileSync(options.log, name === "rust-tests" ? LIBTEST_FAILED_LOG : `${name} output\n`);
        const failed = name === "rust-tests";
        return {
          code: failed ? 101 : 0,
          signal: null,
          pid: 100 + executed.length,
          interrupted: false,
          cleanup: { state: "reaped", trigger: "command-exit", pids: [] },
        };
      },
    });
    assert.deepEqual(executed, [
      "fmt", "cargo-check", "typescript", "node-helper-tests", "rust-tests", "vitest",
    ], result.error);
    assert.equal(result.state, "failed");
    assert.equal(result.exitCode, 101);
    assert.equal(result.input.eligible, false);
    assert.equal(result.cancelled, undefined);
    assert.equal(result.interrupted, undefined);
    assert.deepEqual(
      result.stages.map(({ name, state, code }) => ({ name, state, code })),
      [
        { name: "fmt", state: "passed", code: 0 },
        { name: "cargo-check", state: "passed", code: 0 },
        { name: "typescript", state: "passed", code: 0 },
        { name: "node-helper-tests", state: "passed", code: 0 },
        { name: "rust-tests", state: "failed", code: 101 },
        { name: "vitest", state: "passed", code: 0 },
      ],
    );
    const summary = await summarize(runDir);
    assert.match(summary, /^FAIL /u);
    assert.match(summary, /^rust-tests: failed exit=101 /mu);
    assert.match(summary, /^vitest: passed exit=0 /mu);
  });
});

test("full gate continues after completed node-helper-tests failure through rust-tests and vitest and still ends FAIL", async (t) => {
  await repository(t, async (root, env) => {
    const executed = [];
    const stages = [
      stage("fmt"),
      stage("cargo-check"),
      stage("typescript"),
      { ...stage("node-helper-tests"), args: ["--test", "scripts/mock.test.mjs"], durationReport: "node-test-events" },
      stage("rust-tests"),
      stage("vitest"),
    ];
    const runDir = await createRun({ root, full: true, input: "commit", stages }, env);
    const controller = new AbortController();
    const key = randomBytes(32).toString("hex");
    const result = await executeRun(runDir, env, {
      cancellationController: controller,
      cancellationKey: key,
      uiSetup: inProcessUiSetup,
      ownedCommand: async (_command, args, options) => {
        const name = basename(options.log, ".log");
        executed.push(name);
        writeFileSync(options.log, `${name} output\n`);
        const failed = name === "node-helper-tests";
        if (failed) {
          const destArg = args.find((arg) => arg.startsWith("--test-reporter-destination=") && arg.endsWith(".jsonl"));
          assert.ok(destArg, "node-helper-tests stage should receive a JSONL reporter destination");
          const artifact = destArg.slice("--test-reporter-destination=".length);
          const file = join(root, "scripts", "mock.test.mjs");
          writeFileSync(artifact, [
            JSON.stringify({ type: "test:start", name: "fails", nesting: 0, file }),
            JSON.stringify({ type: "test:fail", name: "fails", nesting: 0, file }),
            JSON.stringify({ type: "test:summary", name: null, nesting: null, file }),
            JSON.stringify({ type: "test:summary", name: null, nesting: null, file: null }),
          ].join("\n") + "\n");
        }
        return {
          code: failed ? 1 : 0,
          signal: null,
          pid: 200 + executed.length,
          interrupted: false,
          cleanup: { state: "reaped", trigger: "command-exit", pids: [] },
        };
      },
    });
    assert.deepEqual(executed, [
      "fmt", "cargo-check", "typescript", "node-helper-tests", "rust-tests", "vitest",
    ], result.error);
    assert.equal(result.state, "failed");
    assert.equal(result.exitCode, 1);
    assert.equal(result.input.eligible, false);
    assert.deepEqual(
      result.stages.map(({ name, state }) => [name, state]),
      [
        ["fmt", "passed"],
        ["cargo-check", "passed"],
        ["typescript", "passed"],
        ["node-helper-tests", "failed"],
        ["rust-tests", "passed"],
        ["vitest", "passed"],
      ],
    );
  });
});

for (const failingStage of ["fmt", "cargo-check", "typescript"]) {
  test(`full gate stops on ${failingStage} failure and leaves later stages unrun`, async (t) => {
    await repository(t, async (root, env) => {
      const executed = [];
      const allStages = ["fmt", "cargo-check", "typescript", "node-helper-tests", "rust-tests", "vitest"];
      const runDir = await createRun({
        root, full: true, input: "commit", stages: allStages.map((name) => stage(name)),
      }, env);
      const controller = new AbortController();
      const key = randomBytes(32).toString("hex");
      const result = await executeRun(runDir, env, {
        cancellationController: controller,
        cancellationKey: key,
        uiSetup: inProcessUiSetup,
        ownedCommand: async (_command, _args, options) => {
          const name = basename(options.log, ".log");
          executed.push(name);
          writeFileSync(options.log, `${name} output\n`);
          const failed = name === failingStage;
          return {
            code: failed ? 1 : 0,
            signal: null,
            pid: 300 + executed.length,
            interrupted: false,
            cleanup: { state: "reaped", trigger: "command-exit", pids: [] },
          };
        },
      });
      const failIndex = allStages.indexOf(failingStage);
      assert.deepEqual(executed, allStages.slice(0, failIndex + 1), result.error);
      assert.equal(result.state, "failed");
      assert.equal(result.exitCode, 1);
      assert.equal(result.input.eligible, false);
      assert.deepEqual(
        result.stages.map(({ name, state }) => [name, state]),
        allStages.map((name, index) => [
          name,
          index < failIndex ? "passed" : index === failIndex ? "failed" : "unrun",
        ]),
      );
    });
  });
}

test("controlled cancellation after a completed rust-tests failure leaves vitest unrun with rust-tests FAIL intact and interruption visible", async (t) => {
  await repository(t, async (root, env) => {
    const executed = [];
    const stages = [
      stage("fmt"),
      stage("cargo-check"),
      stage("typescript"),
      stage("node-helper-tests"),
      stage("rust-tests"),
      stage("vitest"),
    ];
    const runDir = await createRun({ root, full: true, input: "commit", stages }, env);
    const request = json(join(runDir, "request.json"));
    const controller = new AbortController();
    const key = randomBytes(32).toString("hex");
    let activeStage = null;
    const result = await executeRun(runDir, env, {
      cancellationController: controller,
      cancellationKey: key,
      uiSetup: inProcessUiSetup,
      commandPhase: () => () => {
        if (activeStage === "rust-tests") {
          activeStage = null;
          requestRunCancellation(runDir, request, json(join(runDir, "results.json")), key, false);
        }
      },
      ownedCommand: async (_command, _args, options) => {
        const name = basename(options.log, ".log");
        activeStage = name;
        executed.push(name);
        writeFileSync(options.log, name === "rust-tests" ? LIBTEST_FAILED_LOG : `${name} output\n`);
        const failed = name === "rust-tests";
        return {
          code: failed ? 101 : 0,
          signal: null,
          pid: 400 + executed.length,
          interrupted: false,
          cleanup: { state: "reaped", trigger: "command-exit", pids: [] },
        };
      },
    });
    assert.deepEqual(executed, [
      "fmt", "cargo-check", "typescript", "node-helper-tests", "rust-tests",
    ], result.error);
    assert.equal(result.state, "failed");
    assert.equal(result.exitCode, 101);
    assert.equal(result.input.eligible, false);
    assert.equal(result.interrupted, true);
    assert.equal(result.cancelled, true);
    assert.equal(result.reason, "cancelled");
    assert.match(result.error ?? "", /interrupted: operator cancelled the run/u);
    assert.deepEqual(
      result.stages.map(({ name, state, code, interrupted }) => ({ name, state, code, interrupted })),
      [
        { name: "fmt", state: "passed", code: 0, interrupted: false },
        { name: "cargo-check", state: "passed", code: 0, interrupted: false },
        { name: "typescript", state: "passed", code: 0, interrupted: false },
        { name: "node-helper-tests", state: "passed", code: 0, interrupted: false },
        { name: "rust-tests", state: "failed", code: 101, interrupted: false },
        { name: "vitest", state: "unrun", code: undefined, interrupted: undefined },
      ],
    );
    const summary = await summarize(runDir);
    assert.match(summary, /^CANCELLED .+ exit=101$/mu);
    assert.match(summary, /^rust-tests: failed exit=101 /mu);
    assert.match(summary, /^vitest: unrun /mu);
    assert.match(summary, /interrupted: operator cancelled the run/u);
  });
});

for (const [label, rustOutcome] of [
  ["owner error", { code: 1, error: "owner protocol failed", signal: null, pid: 501, interrupted: false, cleanup: { state: "reaped", trigger: "command-exit", pids: [] } }],
  ["unresolved cleanup", { code: 101, signal: null, pid: 502, interrupted: false, cleanup: { state: "unresolved", trigger: "command-exit", pids: [502] } }],
  ["POSIX signal termination", { code: null, signal: "SIGTERM", pid: 503, interrupted: false, cleanup: { state: "reaped", trigger: "command-exit", pids: [] } }],
  ["Windows crash status", { code: 0xC000013A, signal: null, pid: 504, interrupted: false, cleanup: { state: "reaped", trigger: "command-exit", pids: [] } }],
]) {
  test(`full gate hard-stops after rust-tests ${label} and leaves vitest unrun`, async (t) => {
    await repository(t, async (root, env) => {
      const executed = [];
      const stages = [
        stage("fmt"),
        stage("cargo-check"),
        stage("typescript"),
        stage("node-helper-tests"),
        stage("rust-tests"),
        stage("vitest"),
      ];
      const runDir = await createRun({ root, full: true, input: "commit", stages }, env);
      const controller = new AbortController();
      const key = randomBytes(32).toString("hex");
      const result = await executeRun(runDir, env, {
        cancellationController: controller,
        cancellationKey: key,
        uiSetup: inProcessUiSetup,
        ownedCommand: async (_command, _args, options) => {
          const name = basename(options.log, ".log");
          executed.push(name);
          writeFileSync(options.log, name === "rust-tests" ? LIBTEST_FAILED_LOG : `${name} output\n`);
          if (name === "rust-tests") return rustOutcome;
          return {
            code: 0,
            signal: null,
            pid: 500 + executed.length,
            interrupted: false,
            cleanup: { state: "reaped", trigger: "command-exit", pids: [] },
          };
        },
      });
      assert.deepEqual(executed, [
        "fmt", "cargo-check", "typescript", "node-helper-tests", "rust-tests",
      ], result.error);
      assert.equal(result.state, "failed");
      assert.equal(result.stages[4].state, "failed");
      assert.equal(result.stages[5].state, "unrun");
    });
  });
}

test("full gate preserves the first failing stage exit code when a continued later test stage also fails", async (t) => {
  await repository(t, async (root, env) => {
    const executed = [];
    const stages = [
      stage("fmt"),
      stage("cargo-check"),
      stage("typescript"),
      stage("node-helper-tests"),
      stage("rust-tests"),
      stage("vitest"),
    ];
    const runDir = await createRun({ root, full: true, input: "commit", stages }, env);
    const controller = new AbortController();
    const key = randomBytes(32).toString("hex");
    const result = await executeRun(runDir, env, {
      cancellationController: controller,
      cancellationKey: key,
      uiSetup: inProcessUiSetup,
      ownedCommand: async (_command, _args, options) => {
        const name = basename(options.log, ".log");
        executed.push(name);
        writeFileSync(options.log, name === "rust-tests" ? LIBTEST_FAILED_LOG : `${name} output\n`);
        const code = name === "rust-tests" ? 101 : name === "vitest" ? 1 : 0;
        return {
          code,
          signal: null,
          pid: 600 + executed.length,
          interrupted: false,
          cleanup: { state: "reaped", trigger: "command-exit", pids: [] },
        };
      },
    });
    assert.deepEqual(executed, [
      "fmt", "cargo-check", "typescript", "node-helper-tests", "rust-tests", "vitest",
    ], result.error);
    assert.equal(result.state, "failed");
    assert.equal(result.exitCode, 101);
    assert.equal(result.input.eligible, false);
    assert.deepEqual(
      result.stages.map(({ name, state, code }) => ({ name, state, code })),
      [
        { name: "fmt", state: "passed", code: 0 },
        { name: "cargo-check", state: "passed", code: 0 },
        { name: "typescript", state: "passed", code: 0 },
        { name: "node-helper-tests", state: "passed", code: 0 },
        { name: "rust-tests", state: "failed", code: 101 },
        { name: "vitest", state: "failed", code: 1 },
      ],
    );
    const summary = await summarize(runDir);
    assert.match(summary, /^FAIL .+ exit=101$/mu);
    assert.match(summary, /^rust-tests: failed exit=101 /mu);
    assert.match(summary, /^vitest: failed exit=1 /mu);
  });
});

for (const [label, rustOutcome, rustLog] of [
  [
    "Cargo 101 with abnormal test-binary abort diagnostic",
    { code: 101, signal: null, pid: 505, interrupted: false, cleanup: { state: "reaped", trigger: "command-exit", pids: [] } },
    `${LIBTEST_FAILED_LOG}error: process didn't exit successfully: \`target/debug/deps/termal-deadbeef.exe\` (exit code: 0xc0000409, STATUS_STACK_BUFFER_OVERRUN)\n`,
  ],
  [
    "non-101 Git Bash translated status 127",
    { code: 127, signal: null, pid: 506, interrupted: false, cleanup: { state: "reaped", trigger: "command-exit", pids: [] } },
    LIBTEST_FAILED_LOG,
  ],
  [
    "non-101 Git Bash translated status 512",
    { code: 512, signal: null, pid: 507, interrupted: false, cleanup: { state: "reaped", trigger: "command-exit", pids: [] } },
    LIBTEST_FAILED_LOG,
  ],
  [
    "Cargo 101 never-executed binary with no libtest summary",
    { code: 101, signal: null, pid: 508, interrupted: false, cleanup: { state: "reaped", trigger: "command-exit", pids: [] } },
    "error: could not execute process `target/debug/deps/termal-deadbeef.exe` (never executed)\n",
  ],
]) {
  test(`full gate stops before vitest on rust-tests ${label}`, async (t) => {
    await repository(t, async (root, env) => {
      const executed = [];
      const stages = [
        stage("fmt"),
        stage("cargo-check"),
        stage("typescript"),
        stage("node-helper-tests"),
        stage("rust-tests"),
        stage("vitest"),
      ];
      const runDir = await createRun({ root, full: true, input: "commit", stages }, env);
      const controller = new AbortController();
      const key = randomBytes(32).toString("hex");
      const result = await executeRun(runDir, env, {
        cancellationController: controller,
        cancellationKey: key,
        uiSetup: inProcessUiSetup,
        ownedCommand: async (_command, _args, options) => {
          const name = basename(options.log, ".log");
          executed.push(name);
          writeFileSync(options.log, name === "rust-tests" ? rustLog : `${name} output\n`);
          if (name === "rust-tests") return rustOutcome;
          return {
            code: 0,
            signal: null,
            pid: 510 + executed.length,
            interrupted: false,
            cleanup: { state: "reaped", trigger: "command-exit", pids: [] },
          };
        },
      });
      assert.deepEqual(executed, [
        "fmt", "cargo-check", "typescript", "node-helper-tests", "rust-tests",
      ], result.error);
      assert.equal(result.state, "failed");
      assert.equal(result.exitCode, rustOutcome.code);
      assert.equal(result.stages[4].state, "failed");
      assert.equal(result.stages[5].state, "unrun");
    });
  });
}

test("full gate stops before vitest when real test-temp-root wrapper relays an abnormal child termination", async (t) => {
  await repository(t, async (root, env) => {
    const wrapperScript = join(dirname(fileURLToPath(import.meta.url)), "test-temp-root.mjs");
    const childCode = process.platform === "win32"
      ? "process.exit(0xC000013A)"
      : "process.kill(process.pid, 'SIGTERM')";
    const stages = [
      stage("fmt"),
      stage("cargo-check"),
      stage("typescript"),
      stage("node-helper-tests"),
      {
        ...stage("rust-tests"),
        command: process.execPath,
        args: [wrapperScript, process.execPath, "-e", childCode],
      },
      stage("vitest"),
    ];
    const runDir = await createRun({ root, full: true, input: "commit", stages }, env);
    const controller = new AbortController();
    const key = randomBytes(32).toString("hex");
    const executed = [];
    const result = await executeRun(runDir, env, {
      cancellationController: controller,
      cancellationKey: key,
      uiSetup: inProcessUiSetup,
      ownedCommand: async (command, args, options) => {
        const name = basename(options.log, ".log");
        executed.push(name);
        if (name === "rust-tests") {
          return runOwnedCommand(command, args, options);
        }
        writeFileSync(options.log, `${name} output\n`);
        return {
          code: 0,
          signal: null,
          pid: 750 + executed.length,
          interrupted: false,
          cleanup: { state: "reaped", trigger: "command-exit", pids: [] },
        };
      },
    });
    assert.deepEqual(executed, [
      "fmt", "cargo-check", "typescript", "node-helper-tests", "rust-tests",
    ], result.error);
    assert.equal(result.state, "failed");
    assert.equal(result.stages[4].state, "failed");
    if (process.platform === "win32") {
      assert.equal(result.stages[4].code, 0xC000013A);
      assert.equal(result.stages[4].signal, null);
    } else {
      assert.equal(result.stages[4].code, null);
      assert.equal(result.stages[4].signal, "SIGTERM");
    }
    assert.equal(result.stages[5].state, "unrun");
  });
});

test("full gate preserves FAIL and investigation handoff when plain cancel crosses a hard-stopping rust-tests crash", async (t) => {
  await repository(t, async (root, env) => {
    const executed = [];
    const stages = [
      stage("fmt"),
      stage("cargo-check"),
      stage("typescript"),
      stage("node-helper-tests"),
      stage("rust-tests"),
      stage("vitest"),
    ];
    const runDir = await createRun({ root, full: true, input: "commit", stages }, env);
    const request = json(join(runDir, "request.json"));
    const controller = new AbortController();
    const key = randomBytes(32).toString("hex");
    const result = await executeRun(runDir, env, {
      cancellationController: controller,
      cancellationKey: key,
      uiSetup: inProcessUiSetup,
      ownedCommand: async (_command, _args, options) => {
        const name = basename(options.log, ".log");
        executed.push(name);
        writeFileSync(options.log, `${name} output\n`);
        if (name === "rust-tests") {
          requestRunCancellation(runDir, request, json(join(runDir, "results.json")), key, false);
          return {
            code: 0xC000013A,
            signal: null,
            pid: 509,
            interrupted: false,
            cleanup: { state: "reaped", trigger: "command-exit", pids: [] },
          };
        }
        return {
          code: 0,
          signal: null,
          pid: 510 + executed.length,
          interrupted: false,
          cleanup: { state: "reaped", trigger: "command-exit", pids: [] },
        };
      },
    });
    assert.deepEqual(executed, [
      "fmt", "cargo-check", "typescript", "node-helper-tests", "rust-tests",
    ], result.error);
    assert.equal(result.state, "failed");
    assert.equal(result.exitCode, 0xC000013A);
    assert.equal(Boolean(result.cancelled), false);
    assert.equal(Boolean(result.interrupted), false);
    assert.equal(result.stages[4].state, "failed");
    assert.equal(result.stages[5].state, "unrun");
    assert.ok(result.failureInvestigation, "expected failure investigation handoff on hard-stop crash");
    const summary = await summarize(runDir);
    assert.match(summary, new RegExp(`^FAIL .+ exit=${0xC000013A}$`, "mu"));
    assert.doesNotMatch(summary, /^CANCELLED /mu);
    assert.match(summary, /^rust-tests: failed /mu);
    assert.match(summary, /^vitest: unrun /mu);
  });
});

test("full gate continues after a real node-helper-tests assertion failure but hard-stops on worker termination", async (t) => {
  for (const [label, body, expectedExecuted, expectedLaterState, extraFiles] of [
    [
      "ordinary assertion failure from imported helper module",
      'import { registerFailingCase } from "./helper-cases.mjs"; registerFailingCase();\n',
      ["fmt", "cargo-check", "typescript", "node-helper-tests", "rust-tests", "vitest"],
      "passed",
      {
        "helper-cases.mjs": 'import test from "node:test"; import assert from "node:assert/strict"; export function registerFailingCase() { test("fails cleanly", () => { assert.equal(1, 2); }); }\n',
      },
    ],
    [
      "worker termination by signal",
      'import test from "node:test"; test("worker terminated", () => { process.kill(process.pid, "SIGTERM"); });\n',
      ["fmt", "cargo-check", "typescript", "node-helper-tests"],
      "unrun",
    ],
    [
      "assertion failure followed by worker termination in same file",
      'import test from "node:test"; import assert from "node:assert/strict"; test("fails first", async () => { await new Promise((resolve) => setImmediate(resolve)); assert.equal(1, 2); }); test("worker exits after earlier failure", async () => { await new Promise((resolve) => setImmediate(resolve)); process.exit(2); });\n',
      ["fmt", "cargo-check", "typescript", "node-helper-tests"],
      "unrun",
    ],
  ]) {
    await t.test(label, async (subtest) => {
      await repository(subtest, async (root, env) => {
        const helperDir = mkdtempSync(join(testTempDirectory(), "node-helper-worker-"));
        subtest.after(() => rmSync(helperDir, { recursive: true, force: true }));
        const helperFile = join(helperDir, "sample.test.mjs");
        for (const [fileName, contents] of Object.entries(extraFiles ?? {})) {
          writeFileSync(join(helperDir, fileName), contents);
        }
        writeFileSync(helperFile, body);
        const { NODE_TEST_CONTEXT: _parentRunner, ...runnerEnv } = env;
        const executed = [];
        const stages = [
          stage("fmt"),
          stage("cargo-check"),
          stage("typescript"),
          {
            ...stage("node-helper-tests"),
            command: process.execPath,
            args: ["--test", helperFile],
            durationReport: "node-test-events",
          },
          stage("rust-tests"),
          stage("vitest"),
        ];
        const runDir = await createRun({ root, full: true, input: "commit", stages }, runnerEnv);
        const controller = new AbortController();
        const key = randomBytes(32).toString("hex");
        const result = await executeRun(runDir, runnerEnv, {
          cancellationController: controller,
          cancellationKey: key,
          uiSetup: inProcessUiSetup,
          ownedCommand: async (command, args, options) => {
            const name = basename(options.log, ".log");
            executed.push(name);
            if (name === "node-helper-tests") {
              return runOwnedCommand(command, args, options);
            }
            writeFileSync(options.log, `${name} output\n`);
            return {
              code: 0,
              signal: null,
              pid: 800 + executed.length,
              interrupted: false,
              cleanup: { state: "reaped", trigger: "command-exit", pids: [] },
            };
          },
        });
        assert.deepEqual(executed, expectedExecuted, result.error);
        assert.equal(result.state, "failed");
        assert.equal(result.exitCode, 1);
        assert.equal(result.stages[3].state, "failed");
        assert.equal(result.stages[4].state, expectedLaterState);
        assert.equal(result.stages[5].state, expectedLaterState);
      });
    });
  }
});

test("full gate hard-stops when node-helper-tests emits an incomplete event report", async (t) => {
  for (const [label, nodeArgs, buildLines] of [
    [
      "missing aggregate summary",
      ["--test", "scripts/truncated.test.mjs"],
      (root) => {
        const file = join(root, "scripts", "truncated.test.mjs");
        return [
          JSON.stringify({ type: "test:start", name: "fails", nesting: 0, file }),
          JSON.stringify({ type: "test:fail", name: "fails", nesting: 0, file }),
          JSON.stringify({ type: "test:summary", name: null, nesting: null, file }),
        ];
      },
    ],
    [
      "missing worker entry file summary",
      ["--test", "scripts/first.test.mjs", "scripts/second.test.mjs"],
      (root) => {
        const file = join(root, "scripts", "first.test.mjs");
        return [
          JSON.stringify({ type: "test:start", name: "fails", nesting: 0, file }),
          JSON.stringify({ type: "test:fail", name: "fails", nesting: 0, file }),
          JSON.stringify({ type: "test:summary", name: null, nesting: null, file }),
          JSON.stringify({ type: "test:summary", name: null, nesting: null, file: null }),
        ];
      },
    ],
  ]) {
    await t.test(label, async (subtest) => {
      await repository(subtest, async (root, env) => {
        const executed = [];
        const stages = [
          stage("fmt"),
          stage("cargo-check"),
          stage("typescript"),
          { ...stage("node-helper-tests"), args: nodeArgs, durationReport: "node-test-events" },
          stage("rust-tests"),
          stage("vitest"),
        ];
        const runDir = await createRun({ root, full: true, input: "commit", stages }, env);
        const controller = new AbortController();
        const key = randomBytes(32).toString("hex");
        const result = await executeRun(runDir, env, {
          cancellationController: controller,
          cancellationKey: key,
          uiSetup: inProcessUiSetup,
          ownedCommand: async (_command, args, options) => {
            const name = basename(options.log, ".log");
            executed.push(name);
            writeFileSync(options.log, `${name} output\n`);
            const failed = name === "node-helper-tests";
            if (failed) {
              const destArg = args.find((arg) => arg.startsWith("--test-reporter-destination=") && arg.endsWith(".jsonl"));
              assert.ok(destArg, "node-helper-tests stage should receive a JSONL reporter destination");
              const artifact = destArg.slice("--test-reporter-destination=".length);
              writeFileSync(artifact, buildLines(root).join("\n") + "\n");
            }
            return {
              code: failed ? 1 : 0,
              signal: null,
              pid: 900 + executed.length,
              interrupted: false,
              cleanup: { state: "reaped", trigger: "command-exit", pids: [] },
            };
          },
        });
        assert.deepEqual(executed, ["fmt", "cargo-check", "typescript", "node-helper-tests"], result.error);
        assert.equal(result.state, "failed");
        assert.equal(result.exitCode, 1);
        assert.equal(result.stages[3].state, "failed");
        assert.equal(result.stages[4].state, "unrun");
        assert.equal(result.stages[5].state, "unrun");
      });
    });
  }
});
});
