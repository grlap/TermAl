// Exercises Rust toolchain preflight failure and compiler selection provenance.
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
