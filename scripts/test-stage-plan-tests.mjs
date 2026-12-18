// The declared stage plans (test-stage-plan.mjs): the facts a plan states
// that a recorded shell command would otherwise have to be parsed for, which
// stored stages are TermAl's, and that the launcher's checks read a declared
// stage from its plan (test-launcher.mjs `fullGatePlan`,
// `expectedStageEntries`; test-counts.mjs `windowsFixtureBudgetPlan`), on
// every platform's path rules. It launches nothing.
// Loaded by test-launcher-plan.test.mjs, which the helper test list already
// names: the host compares a full gate's helper arguments with the list it
// was built with, so the list itself stays as it is.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import nodePath from "node:path";
import { windowsFixtureBudgetPlan } from "./test-counts.mjs";
import { categoryStage, expectedStageEntries, fullGatePlan, liveStage } from "./test-launcher.mjs";
import {
  applyStageEnvironment,
  categoryStageDeclaration,
  fullGateDeclarations,
  liveStageDeclaration,
  ownedStageDeclaration,
  ownedStageLaunchPlan,
  stageLaunchPlan,
  stageRecord,
} from "./test-stage-plan.mjs";

const names = ["fmt", "cargo-check", "typescript", "node-helper-tests", "rust-tests", "vitest"];
const bindings = (resolved) => Object.fromEntries(names.map((name) => [name, resolved[name]]));

const mac = {
  platform: "darwin",
  node: "/opt/homebrew/bin/node",
  root: "/Users/runner/TermAl/.tmp/wt-ref",
  runDir: "/Users/runner/TermAl/.git/worktrees/wt-ref/review-runs/test-mac",
  reporterUrl: "file:///Users/runner/TermAl/.tmp/wt-ref/scripts/node-test-duration-reporter.mjs",
  executables: bindings({
    fmt: "/Users/runner/.cargo/bin/cargo",
    "cargo-check": "/Users/runner/.cargo/bin/cargo",
    typescript: "/opt/homebrew/bin/node",
    "node-helper-tests": "/opt/homebrew/bin/node",
    "rust-tests": "/bin/sh",
    vitest: "/opt/homebrew/bin/node",
  }),
};

const linux = {
  ...mac,
  platform: "linux",
  node: "/usr/bin/node",
  root: "/srv/TermAl",
  runDir: "/srv/TermAl/.git/review-runs/test-linux",
};

const windows = {
  platform: "win32",
  node: "C:\\Program Files\\nodejs\\node.exe",
  gitBash: "C:\\Program Files\\Git\\bin\\bash.exe",
  root: "F:\\GitHub\\TermAl\\.tmp\\wt-ref",
  runDir: "F:\\GitHub\\TermAl\\.git\\worktrees\\wt-ref\\review-runs\\test-win",
  reporterUrl: "file:///F:/GitHub/TermAl/.tmp/wt-ref/scripts/node-test-duration-reporter.mjs",
  executables: bindings({
    fmt: "C:\\Users\\runner\\.cargo\\bin\\cargo.exe",
    "cargo-check": "C:\\Users\\runner\\.cargo\\bin\\cargo.exe",
    typescript: "C:\\Program Files\\nodejs\\node.exe",
    "node-helper-tests": "C:\\Program Files\\nodejs\\node.exe",
    "rust-tests": "C:\\Program Files\\Git\\bin\\bash.exe",
    vitest: "C:\\Program Files\\nodejs\\node.exe",
  }),
};

// The UI projects a checkout's manifest declares, as a run's host passes them.
const uiProjects = ["unit", "component", "heavy", "app"];
const hosts = [mac, linux, windows].map((host) => ({ ...host, uiProjects }));
const launcherEnv = (host) => (host.gitBash ? { TERMAL_TEST_GIT_BASH: host.gitBash } : {});
const liveNames = ["tests::root_recovery_live::first_case", "tests::root_recovery_live::second_case"];
const gateRecords = (host) => fullGateDeclarations().map((declaration) => stageRecord(declaration, host));
const declarationOf = (name) => fullGateDeclarations().find((declaration) => declaration.name === name);

// The launcher's stage builders render the declarations, so the expected
// commands, arguments and directories are written out here, not rebuilt.
test("stage plan: each declared stage renders this command, these arguments and this directory", () => {
  const helperPlan = JSON.parse(readFileSync(new URL("./test-launcher-helper-plan.json", import.meta.url), "utf8"));
  const helperArgs = ["--test", "--test-force-exit", `--test-timeout=${helperPlan.timeoutMs}`, ...helperPlan.files];
  const wholeSuite = ["--bin", "termal", "root_recovery_live", "--", "--ignored", "--test-threads=1", "--nocapture"];
  const namedTests = ["--bin", "termal", "--", "--ignored", "--exact", "--test-threads=1", "--nocapture", ...liveNames];
  const expected = (host, shell, rust, live) => ({
    gate: [
      { name: "fmt", command: "cargo", args: ["fmt", "--check"] },
      { name: "cargo-check", command: "cargo", args: ["check"] },
      { name: "typescript", command: host.node, args: ["node_modules/typescript/bin/tsc", "--noEmit"], cwd: "ui" },
      { name: "node-helper-tests", command: host.node, args: helperArgs, durationReport: "node-test-events" },
      { name: "rust-tests", command: shell, args: rust, durationReport: "unavailable" },
      { name: "vitest", command: host.node, args: ["node_modules/vitest/vitest.mjs", "run"], cwd: "ui",
        durationReport: "vitest-json", uiProjects: "all" },
    ],
    whole: { name: "engram-live", command: shell, args: live(wholeSuite) },
    named: { name: "engram-live", command: shell, args: live(namedTests), liveTests: liveNames },
    category: { name: "ui-unit", command: host.node, args: ["node_modules/vitest/vitest.mjs", "run", "--project", "unit"],
      cwd: "ui", durationReport: "vitest-json", uiProjects: ["unit"] },
    directories: ["", "", "ui", "", "", "ui"],
  });
  const cases = [
    [windows, expected(windows, windows.gitBash, ["-c", "exec scripts/test-rust.sh"],
      (args) => ["-c", 'exec scripts/test-rust.sh "$@"', "termal-live", ...args]), "\\"],
    [linux, expected(linux, "sh", ["scripts/test-rust.sh"], (args) => ["scripts/test-rust.sh", ...args]), "/"],
    [mac, expected(mac, "sh", ["scripts/test-rust.sh"], (args) => ["scripts/test-rust.sh", ...args]), "/"],
  ];
  for (const [host, { gate, whole, named, category, directories }, separator] of cases) {
    const records = gateRecords(host);
    assert.deepEqual(records, gate, host.platform);
    // A run stores its stages as JSON and a reader compares them exactly, so
    // the field order is part of the record.
    assert.equal(JSON.stringify(records), JSON.stringify(gate), host.platform);
    assert.deepEqual(stageRecord(liveStageDeclaration([]), host), whole, host.platform);
    assert.deepEqual(stageRecord(liveStageDeclaration(liveNames), host), named, host.platform);
    assert.deepEqual(stageRecord(categoryStageDeclaration({ name: "unit" }), host), category, host.platform);
    assert.deepEqual(
      fullGateDeclarations().map((declaration) => stageLaunchPlan(declaration, host).cwd),
      directories.map((directory) => (directory ? `${host.root}${separator}${directory}` : host.root)),
      host.platform);
  }
});

test("stage plan: plans rebuild the gate plan a run is compared with, and name each stage's directory", () => {
  for (const host of hosts) {
    const plans = fullGateDeclarations().map((declaration) => stageLaunchPlan(declaration, { ...host, full: true }));
    const gate = fullGatePlan(host);
    assert.equal(gate.planSchema, 1);
    assert.deepEqual(plans.map(({ stage }) => stage), gate.stages);
    // The directory a plan names is the one a run of that stage records.
    assert.deepEqual(plans.map(({ name, cwd }) => ({ name, cwd })),
      expectedStageEntries(plans.map(({ stage }) => stage), host).map(({ name, cwd }) => ({ name, cwd })));
  }
});

test("stage plan: a Rust stage states its Cargo arguments, checkout and fixture needs apart from its shell text", () => {
  const plan = (declaration, host) => stageLaunchPlan(declaration, { ...host, full: true });
  // Windows records `bash -c "exec …"` and POSIX `sh script`; the plan's own
  // facts are the same on both.
  assert.deepEqual(plan(declarationOf("rust-tests"), windows).stage.args, ["-c", "exec scripts/test-rust.sh"]);
  assert.deepEqual(plan(declarationOf("rust-tests"), mac).stage.args, ["scripts/test-rust.sh"]);
  for (const host of hosts) {
    const rust = plan(declarationOf("rust-tests"), host);
    assert.equal(rust.program, "posix-shell");
    assert.equal(rust.script, "scripts/test-rust.sh");
    assert.deepEqual(rust.args, []);
    assert.equal(rust.cwd, host.root);
    assert.deepEqual(rust.rustFixtures, {
      budget: "wrapper",
      repositoryRoot: host.root,
      wrapperScript: "scripts/test-rust.sh",
      cargoTestArgs: [],
    });
    // Named tests stay whole arguments, in order, whatever the shell form.
    const live = plan(liveStageDeclaration(liveNames), host);
    assert.deepEqual(live.args.slice(-liveNames.length), liveNames);
    assert.deepEqual(live.rustFixtures.cargoTestArgs, live.args);
    assert.deepEqual(live.stage.args.slice(-live.args.length), live.args);
    assert.equal(live.rustFixtures.repositoryRoot, host.root);
    // Stages that run no Rust test need no Rust fixture storage.
    for (const name of ["fmt", "cargo-check", "typescript", "node-helper-tests", "vitest"]) {
      assert.equal(Object.hasOwn(plan(declarationOf(name), host), "rustFixtures"), false, name);
    }
    assert.equal(Object.hasOwn(plan(categoryStageDeclaration({ name: "unit" }), host), "rustFixtures"), false);
  }
});

test("stage plan: only the full gate's Rust stage carries the exit record, in that run's directory", () => {
  const rust = declarationOf("rust-tests");
  assert.deepEqual(stageLaunchPlan(rust, { ...windows, full: true }).environment,
    [{ name: "TERMAL_RUST_EXIT_FILE", value: `${windows.runDir}\\rust-tests.exit`, wslForward: "p" }]);
  assert.deepEqual(stageLaunchPlan(rust, { ...linux, full: true }).environment,
    [{ name: "TERMAL_RUST_EXIT_FILE", value: `${linux.runDir}/rust-tests.exit`, wslForward: "p" }]);
  assert.deepEqual(stageLaunchPlan(rust, { ...linux, full: false }).environment, []);
  assert.deepEqual(stageLaunchPlan(rust, linux).environment, []);
  for (const declaration of [declarationOf("vitest"), liveStageDeclaration(liveNames)]) {
    assert.deepEqual(stageLaunchPlan(declaration, { ...linux, full: true }).environment, []);
  }
});

test("stage plan: a stage starts with its plan's variables, forwarded to Windows programs under WSL", () => {
  const plan = stageLaunchPlan(declarationOf("rust-tests"), { ...linux, full: true });
  const exitFile = `${linux.runDir}/rust-tests.exit`;
  const plain = { PATH: "/usr/bin", WSLENV: "KEEP/u" };
  assert.deepEqual(applyStageEnvironment(plan, plain),
    { PATH: "/usr/bin", WSLENV: "KEEP/u", TERMAL_RUST_EXIT_FILE: exitFile });
  assert.deepEqual(plain, { PATH: "/usr/bin", WSLENV: "KEEP/u" });
  // An earlier forwarding of the same variable is replaced, never repeated.
  assert.deepEqual(applyStageEnvironment(plan, { WSL_INTEROP: "/run/WSL/1_interop", WSLENV: "KEEP/u:TERMAL_RUST_EXIT_FILE:" }),
    { WSL_INTEROP: "/run/WSL/1_interop", WSLENV: "KEEP/u:TERMAL_RUST_EXIT_FILE/p", TERMAL_RUST_EXIT_FILE: exitFile });
  assert.equal(applyStageEnvironment(plan, { WSL_INTEROP: "/run/WSL/1_interop" }).WSLENV, "TERMAL_RUST_EXIT_FILE/p");
  const unplanned = stageLaunchPlan(declarationOf("fmt"), { ...linux, full: true });
  assert.deepEqual(applyStageEnvironment(unplanned, { WSL_INTEROP: "1", WSLENV: "KEEP/u" }),
    { WSL_INTEROP: "1", WSLENV: "KEEP/u" });
});

test("stage plan: a stored stage is TermAl's only when it equals a declared stage's record", () => {
  for (const host of hosts) {
    for (const [index, stage] of gateRecords(host).entries()) {
      assert.equal(ownedStageDeclaration(stage, host), fullGateDeclarations()[index]);
      // What a run stores and reads back is still that stage.
      assert.equal(ownedStageDeclaration(JSON.parse(JSON.stringify(stage)), host), fullGateDeclarations()[index]);
    }
    for (const selected of [[], liveNames]) {
      const owned = ownedStageDeclaration(liveStage(host.platform, launcherEnv(host), selected), host);
      assert.deepEqual(owned?.liveTests, selected.length ? selected : undefined);
      assert.equal(owned?.name, "engram-live");
    }
    const category = ownedStageDeclaration(categoryStage({ name: "unit" }), { ...host, node: process.execPath });
    assert.deepEqual(category?.uiProjects, ["unit"]);

    const rust = gateRecords(host).find(({ name }) => name === "rust-tests");
    const live = liveStage(host.platform, launcherEnv(host), liveNames);
    const opaque = [
      // A gate stage's name on any other command, arguments or directory.
      { ...rust, args: [...rust.args, "--no-run"] },
      { ...rust, command: "cargo", args: ["test"] },
      { ...rust, cwd: "ui" },
      { ...rust, cwd: host.root },
      { ...rust, durationReport: undefined },
      { name: "rust-tests", command: rust.command, args: rust.args },
      { ...rust, extra: true },
      // A gate stage's command under a focused run's name stays a focused command.
      { ...rust, name: "focused" },
      { name: "focused", command: rust.command, args: rust.args },
      // Named tests that the arguments do not run, and names no stage declares.
      { ...live, liveTests: [liveNames[0]] },
      { ...live, liveTests: undefined },
      { ...live, liveTests: "tests::root_recovery_live::first_case" },
      // A live selection no run could request: an option, a test outside
      // the suite, or a repeat.
      ...[["--no-run"], ["tests::other_suite::first_case"], [liveNames[0], liveNames[0]]].map((selected) => ({
        ...live,
        args: [...live.args.slice(0, -liveNames.length), ...selected],
        liveTests: selected,
      })),
      // A category name for another project, more than one project, or a
      // project the checkout's manifest does not declare.
      { ...categoryStage({ name: "unit" }), name: "ui-app" },
      { ...categoryStage({ name: "unit" }), uiProjects: ["unit", "app"] },
      { ...categoryStage({ name: "unit" }), uiProjects: ["../unit"] },
      categoryStage({ name: "panels" }),
      { name: "rust-tests" },
      { command: "sh", args: ["scripts/test-rust.sh"] },
      null,
      "rust-tests",
    ];
    for (const stage of opaque) {
      assert.equal(ownedStageDeclaration(stage, { ...host, node: process.execPath }), undefined, JSON.stringify(stage));
      assert.equal(ownedStageDeclaration(stage, host), undefined, JSON.stringify(stage));
    }
  }
  // The record is the host's: another host's shell or Node is another stage.
  const windowsRust = gateRecords(windows).find(({ name }) => name === "rust-tests");
  assert.equal(ownedStageDeclaration(windowsRust, { ...windows, gitBash: "D:\\other\\bash.exe" }), undefined);
  assert.equal(ownedStageDeclaration(windowsRust, mac), undefined);
  const macVitest = gateRecords(mac).find(({ name }) => name === "vitest");
  assert.equal(ownedStageDeclaration(macVitest, { ...mac, node: "/usr/local/bin/node" }), undefined);
  // Without the checkout's projects no category is known to be TermAl's.
  const unit = categoryStage({ name: "unit" });
  assert.equal(ownedStageDeclaration(unit, { ...mac, node: process.execPath }), undefined);
  assert.equal(ownedStageDeclaration(unit, { ...mac, node: process.execPath, uiProjects })?.name, "ui-unit");
  assert.throws(() => ownedStageDeclaration(unit, { ...mac, uiProjects: "unit" }), /host uiProjects/u);
  assert.throws(() => liveStageDeclaration(liveNames[0]), /must be a list/u);
});

// A request's stages as the launcher hands them to the budget check: each
// with its directory resolved under the host's path rules.
function resolvedStages(host, stages) {
  const path = host.platform === "win32" ? nodePath.win32 : nodePath.posix;
  return stages.map((stage) => ({ ...stage, cwd: path.resolve(host.root, stage.cwd ?? ".") }));
}

test("stage plan: the fixture budget check reads a declared stage from its plan, with the entries its command gave", () => {
  for (const host of hosts) {
    const declarations = [...fullGateDeclarations(), liveStageDeclaration([]), liveStageDeclaration(liveNames),
      categoryStageDeclaration({ name: "unit" })];
    for (const declaration of declarations) {
      const stages = resolvedStages(host, [stageRecord(declaration, host)]);
      const plan = ownedStageLaunchPlan(stageRecord(declaration, host), { ...host, full: true });
      assert.equal(plan.name, declaration.name);
      const label = `${host.platform} ${declaration.name}`;
      // The same checkout, wrapper and budget mode as recognizing the
      // recorded command, so the shared budget applies as it did.
      assert.deepEqual(
        windowsFixtureBudgetPlan({ root: host.root, stages }, host.platform, { stagePlans: [plan] }),
        windowsFixtureBudgetPlan({ root: host.root, stages }, host.platform),
        label);
      // The command is not read: with a plan, any command and arguments in
      // the stage's place give the plan's entries.
      const unreadable = [{ name: declaration.name, command: "cargo.exe", cwd: host.root,
        args: ["test", "--manifest-path", "C:\\elsewhere\\Cargo.toml"] }];
      assert.deepEqual(
        windowsFixtureBudgetPlan({ root: host.root, stages: unreadable }, host.platform, { stagePlans: [plan] }),
        windowsFixtureBudgetPlan({ root: host.root, stages }, host.platform),
        label);
    }
    const rust = stageLaunchPlan(declarationOf("rust-tests"), { ...host, full: true });
    assert.equal(windowsFixtureBudgetPlan({ root: host.root, stages: resolvedStages(host, [rust.stage]) },
      host.platform, { stagePlans: [rust] }).mode, "wrapper");
  }
  // The plan states the wrapper whatever the host's shell file is called, so
  // the checkout's manifest is looked for upward as under Git Bash's own
  // name. Recognizing that command would not know the file for a shell.
  const renamed = { ...windows, uiProjects, gitBash: "D:\\tools\\gate-shell.exe" };
  for (const declaration of [declarationOf("rust-tests"), liveStageDeclaration([]), liveStageDeclaration(liveNames)]) {
    const plan = ownedStageLaunchPlan(stageRecord(declaration, renamed), { ...renamed, full: true });
    assert.equal(plan.stage.command, renamed.gitBash);
    const budget = windowsFixtureBudgetPlan({ root: renamed.root, stages: resolvedStages(renamed, [plan.stage]) },
      "win32", { stagePlans: [plan] });
    assert.deepEqual(budget, windowsFixtureBudgetPlan(
      { root: windows.root, stages: resolvedStages(windows, [stageRecord(declaration, windows)]) }, "win32"));
    assert.deepEqual(budget.repositoryRoots.map((entry) => [entry.path, entry.findManifestUpward]),
      [[windows.root, true]]);
  }
});

test("stage plan: a stage without a plan keeps command recognition beside a declared one", () => {
  for (const host of hosts) {
    const rust = stageRecord(declarationOf("rust-tests"), host);
    const plan = stageLaunchPlan(declarationOf("rust-tests"), { ...host, full: true });
    const focused = [
      { name: "focused", command: "cargo", args: ["test", "--manifest-path", "other/Cargo.toml"] },
      { name: "focused", command: rust.command, args: [...rust.args] },
      { name: "focused", command: "sh", args: ["-c", "scripts/test-rust.sh && echo done"] },
      { name: "focused", command: "node", args: ["--test", "scripts/a.test.mjs"] },
    ];
    for (const stage of focused) {
      assert.equal(ownedStageLaunchPlan(stage, { ...host, full: false }), undefined, JSON.stringify(stage));
      const alone = windowsFixtureBudgetPlan({ root: host.root, stages: resolvedStages(host, [stage]) }, host.platform);
      // No plan given, or none at that position: the same recognition.
      assert.deepEqual(
        windowsFixtureBudgetPlan({ root: host.root, stages: resolvedStages(host, [stage]) }, host.platform,
          { stagePlans: [undefined] }),
        alone, JSON.stringify(stage));
      // Beside a declared stage the focused command adds what it added alone.
      const both = windowsFixtureBudgetPlan({ root: host.root, stages: resolvedStages(host, [rust, stage]) },
        host.platform, { stagePlans: [plan, undefined] });
      assert.deepEqual(both,
        windowsFixtureBudgetPlan({ root: host.root, stages: resolvedStages(host, [rust, stage]) }, host.platform),
        JSON.stringify(stage));
      for (const entry of alone.repositoryRoots) assert.ok(both.repositoryRoots.some((root) =>
        JSON.stringify(root) === JSON.stringify(entry)), JSON.stringify(stage));
    }
  }
});

test("stage plan: every record is its own copy, and only declared stages are rendered or planned", () => {
  // The launcher resolves a run's stages in place; that must not reach the
  // declaration or a later run's record.
  const first = stageRecord(declarationOf("vitest"), mac);
  first.args.push("--changed");
  first.cwd = "/elsewhere";
  first.command = "/resolved/node";
  assert.deepEqual(stageRecord(declarationOf("vitest"), mac), {
    name: "vitest",
    command: mac.node,
    args: ["node_modules/vitest/vitest.mjs", "run"],
    cwd: "ui",
    durationReport: "vitest-json",
    uiProjects: "all",
  });
  const live = stageRecord(liveStageDeclaration(liveNames), mac);
  live.liveTests.length = 0;
  assert.deepEqual(stageRecord(liveStageDeclaration(liveNames), mac).liveTests, liveNames);

  const lookalike = { ...declarationOf("fmt") };
  assert.throws(() => stageRecord(lookalike, mac), /not a TermAl stage declaration/u);
  assert.throws(() => stageLaunchPlan(lookalike, mac), /not a TermAl stage declaration/u);
  assert.throws(() => categoryStageDeclaration({ name: "Panels --run" }), /UI project's name/u);
  assert.throws(() => categoryStageDeclaration(undefined), /UI project's name/u);
});

test("stage plan: missing host values are refused, never filled from this host", () => {
  const fmt = declarationOf("fmt");
  assert.throws(() => stageRecord(fmt, undefined), /host platform/u);
  assert.throws(() => stageRecord(fmt, { ...mac, platform: "" }), /host platform/u);
  assert.throws(() => stageRecord(fmt, { ...mac, node: undefined }), /host node/u);
  assert.throws(() => stageRecord(fmt, { ...windows, gitBash: undefined }), /needs its gitBash/u);
  assert.throws(() => ownedStageDeclaration(gateRecords(mac)[0], { platform: "darwin" }), /host node/u);
  for (const key of ["root", "runDir"]) {
    assert.throws(() => stageLaunchPlan(fmt, { ...mac, [key]: undefined }), new RegExp(`host ${key}`, "u"));
    assert.throws(() => stageLaunchPlan(fmt, { ...mac, [key]: "relative/path" }), new RegExp(`host ${key}`, "u"));
    // A path is absolute under the described host's rules, not this one's.
    assert.throws(() => stageLaunchPlan(fmt, { ...mac, [key]: windows[key] }), new RegExp(`host ${key}`, "u"));
    // A Windows path with no drive or share would take this process's drive.
    for (const rooted of ["\\repo", "/srv/TermAl", "C:repo"]) {
      assert.throws(() => stageLaunchPlan(fmt, { ...windows, [key]: rooted }), new RegExp(`host ${key}`, "u"), rooted);
    }
  }
  assert.equal(stageLaunchPlan(fmt, { ...windows, root: "\\\\server\\share\\TermAl" }).cwd,
    "\\\\server\\share\\TermAl");
  // Path rules follow the described platform on any host.
  assert.equal(stageLaunchPlan(declarationOf("typescript"), windows).cwd, `${windows.root}\\ui`);
  assert.equal(stageLaunchPlan(declarationOf("typescript"), linux).cwd, `${linux.root}/ui`);
});
