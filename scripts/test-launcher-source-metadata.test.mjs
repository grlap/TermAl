// Exercises source metadata, disk-space preflight, cancellation, and compiler probe contracts.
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

const sourceMetadataPlatform = {
  os: { win32: "windows", darwin: "macos", linux: "linux" }[process.platform],
  arch: { x64: "x86_64", arm64: "aarch64", ia32: "x86" }[process.arch] ?? process.arch,
};

// Native statfs smoke and pure disk-space boundary checks run before any fixture statfs override.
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

describe("launcher-source-metadata-concurrent", { concurrency: 4 }, () => {
// Source identity is asserted from real, disposable Git repositories. A linked
// worktree's .git is a file; its source must still be the checked-out HEAD tree.
for (const linked of [false, true]) {
  test(`launcher source metadata: exact clean ${linked ? "linked" : "main"} worktree`, async (t) => {
    await sourceMetadataRepository(t, async (main, env) => {
      const root = linked ? join(dirname(main), `${basename(main)}-linked`) : main;
      if (linked) {
        await execFileAsync("git", ["worktree", "add", "--quiet", "--detach", root, "HEAD"],
          { cwd: main, env, windowsHide: true });
        removeFixtureOnPass(t, root);
        assert.equal(statSync(join(root, ".git")).isFile(), true);
      }
      const git = async (args) => (await execFileAsync("git", args,
        { cwd: root, env, encoding: "utf8", windowsHide: true })).stdout.trim();
      const expected = { commit: await git(["rev-parse", "HEAD"]), tree: await git(["rev-parse", "HEAD^{tree}"]),
        launcherVersion: await git(["rev-parse", "HEAD:scripts/test-launcher.mjs"]) };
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
});

// Serial tests below mock process-global childProcess.spawn, timers, or console.error.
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
