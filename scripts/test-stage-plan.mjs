// Launch plans for the test stages TermAl itself defines.
//
// Owns: the declaration of each TermAl-owned stage (what it is for, the
// program it runs, that program's arguments, its working directory, its
// environment and its fixture needs) and what follows from a declaration:
// the stage record a run stores (`stageRecord`), the resolved plan that
// validation and execution both read (`stageLaunchPlan`), the environment a
// planned stage starts with (`applyStageEnvironment`), and the check that a
// stored record is one of these stages (`ownedStageDeclaration`,
// `ownedStageLaunchPlan`).
// Does not own: running a stage, finding an executable on disk, the run
// records, a duration report's extra arguments (scripts/test-durations.mjs),
// or a focused run's command. Whatever follows `--` in a focused run is not a
// stage of TermAl's: nothing here matches it, by name or by shape, and it
// keeps the launcher's own command recognition.
//
// A declaration holds no value of any host. What ties a stage to one host is
// an input to the derivations: its path rules (`platform`), the Node its
// stages run under, its Git Bash on Windows, the UI projects its checkout
// declares, and for a plan its repository root, its run directory and whether
// the run is the full gate. Nothing here reads the environment, and the only
// file read is this directory's helper test list.

import { readFileSync } from "node:fs";
import nodePath from "node:path";
import { isDeepStrictEqual } from "node:util";
import { categoryName, categoryPrefix } from "./test-categories-plan.mjs";

const helperTestPlan = JSON.parse(
  readFileSync(new URL("./test-launcher-helper-plan.json", import.meta.url), "utf8"),
);

/** The gate's Rust wrapper, as a stage names it from the repository root. */
const rustWrapperScript = "scripts/test-rust.sh";

/** The programs a declaration can name; each is found on the host later. */
const programs = ["cargo", "node", "posix-shell"];

/** Every declaration this module made; nothing else renders or plans. */
const declared = new WeakSet();

function deepFreeze(value) {
  if (value && typeof value === "object" && !Object.isFrozen(value)) {
    Object.freeze(value);
    for (const member of Object.values(value)) deepFreeze(member);
  }
  return value;
}

function declare(declaration) {
  if (!programs.includes(declaration.program)) {
    throw new Error(`stage ${declaration.name} declares an unknown program: ${declaration.program}`);
  }
  // On Windows the wrapper's arguments reach it as the shell's positional
  // arguments, which need a `$0` ahead of them.
  if (declaration.program === "posix-shell" &&
      (declaration.args.length > 0) !== (declaration.shellArgv0 !== undefined)) {
    throw new Error(`stage ${declaration.name} must name a shell $0 exactly when its script takes arguments`);
  }
  declared.add(deepFreeze(declaration));
  return declaration;
}

const fullGate = Object.freeze([
  declare({
    name: "fmt",
    purpose: "Rust formatting check",
    program: "cargo",
    args: ["fmt", "--check"],
    cwd: ".",
  }),
  declare({
    name: "cargo-check",
    purpose: "Rust compile check",
    program: "cargo",
    args: ["check"],
    cwd: ".",
  }),
  declare({
    name: "typescript",
    purpose: "UI type check",
    program: "node",
    args: ["node_modules/typescript/bin/tsc", "--noEmit"],
    cwd: "ui",
  }),
  declare({
    name: "node-helper-tests",
    purpose: "launcher and script helper tests",
    program: "node",
    args: [
      "--test",
      "--test-force-exit",
      `--test-timeout=${helperTestPlan.timeoutMs}`,
      ...helperTestPlan.files,
    ],
    cwd: ".",
    durationReport: "node-test-events",
  }),
  declare({
    name: "rust-tests",
    purpose: "Rust test suite through the gate's wrapper",
    program: "posix-shell",
    script: rustWrapperScript,
    args: [],
    cwd: ".",
    durationReport: "unavailable",
    // The wrapper writes Cargo's own exit code here, so the gate can tell a
    // failed test from a shell or Node failure with the same code.
    environment: [{ name: "TERMAL_RUST_EXIT_FILE", runFile: "rust-tests.exit", wslForward: "p", gate: "full" }],
    rustFixtures: "wrapper",
  }),
  declare({
    name: "vitest",
    purpose: "UI test suite, every project",
    program: "node",
    args: ["node_modules/vitest/vitest.mjs", "run"],
    cwd: "ui",
    durationReport: "vitest-json",
    // Child rows per UI project, from the run's own report.
    uiProjects: "all",
  }),
]);

/** The full gate's stages, in the order the gate runs them. */
export function fullGateDeclarations() {
  return fullGate;
}

// A full libtest path: plain words joined by `::`, which need no shell
// quoting and can't be read as an option.
const liveTestPath = /^[a-z_][a-z0-9_]*(?:::[a-z_][a-z0-9_]*)+$/u;
const liveSuite = "root_recovery_live";

/**
 * The named tests of a live run, checked before any run directory exists:
 * each a full libtest path inside the root_recovery_live suite, as `--list`
 * prints it, with no repeats. No names selects the whole suite.
 */
export function liveTestSelection(names) {
  if (!Array.isArray(names)) throw new Error("live test names must be a list");
  const selected = [];
  for (const name of names) {
    if (typeof name !== "string" || !liveTestPath.test(name)) {
      throw new Error(`live test name must be a full libtest path (words of a-z, 0-9 and _ joined by ::): ${name}`);
    }
    if (!name.split("::").slice(0, -1).includes(liveSuite)) {
      throw new Error(`live test name is outside the ${liveSuite} suite: ${name}`);
    }
    if (selected.includes(name)) throw new Error(`live test name given twice: ${name}`);
    selected.push(name);
  }
  return selected;
}

/**
 * The live Engram stage: the whole root_recovery_live suite, or exactly the
 * named tests. A selection `liveTestSelection` refuses is refused here, so no
 * such stage is declared.
 */
export function liveStageDeclaration(selection = []) {
  const names = liveTestSelection(selection);
  return declare({
    name: "engram-live",
    purpose: names.length ? "named live Engram recovery tests" : "live Engram recovery suite",
    program: "posix-shell",
    script: rustWrapperScript,
    shellArgv0: "termal-live",
    // The whole suite is selected by its module name; named tests by their
    // exact paths, so a name that matches nothing runs nothing. `--nocapture`
    // keeps fixture provenance and diagnostics in the stage log on success:
    // libtest otherwise discards what passing tests print.
    args: names.length
      ? ["--bin", "termal", "--", "--ignored", "--exact", "--test-threads=1", "--nocapture", ...names]
      : ["--bin", "termal", liveSuite, "--", "--ignored", "--test-threads=1", "--nocapture"],
    cwd: ".",
    rustFixtures: "wrapper",
    ...(names.length ? { liveTests: [...names] } : {}),
  });
}

const uiProjectName = /^[a-z][a-z0-9-]*$/u;

/**
 * One UI category: that Vitest project alone, under the gate's configuration.
 * `project` is a project of the checkout's manifest (ui/test-categories.ts);
 * which projects exist there is the caller's to resolve.
 */
export function categoryStageDeclaration(project) {
  if (typeof project?.name !== "string" || !uiProjectName.test(project.name)) {
    throw new Error("a category stage needs its UI project's name");
  }
  return declare({
    name: categoryName(project),
    purpose: `UI test category ${project.name}`,
    program: "node",
    args: ["node_modules/vitest/vitest.mjs", "run", "--project", project.name],
    cwd: "ui",
    durationReport: "vitest-json",
    uiProjects: [project.name],
  });
}

function declaredStage(declaration) {
  if (!declared.has(declaration)) throw new Error("not a TermAl stage declaration");
  return declaration;
}

function nonemptyString(value) {
  return typeof value === "string" && value.length > 0;
}

/** The host values a stage record needs, checked; none is filled from this host. */
function recordHost(host) {
  if (!host || typeof host !== "object" || !nonemptyString(host.platform)) {
    throw new Error("stage host platform must be a nonempty string");
  }
  if (!nonemptyString(host.node)) throw new Error("stage host node must be a nonempty string");
  if (host.platform === "win32" && !nonemptyString(host.gitBash)) {
    throw new Error("a Windows stage host needs its gitBash");
  }
  return host;
}

// A path that names one place on the described host whatever host reads it.
// A Windows path rooted without a drive or share (`\repo`) is completed from
// the reading process's current drive, so it is not one.
function hostAbsolutePath(path, value) {
  return nonemptyString(value) && path.isAbsolute(value) &&
    (path !== nodePath.win32 || path.parse(value).root.length > 1);
}

/**
 * The stage a run records for `declaration` on `host` ({ platform, node,
 * gitBash }): its name, command and arguments, with the directory and
 * accounting fields the launcher reads. A new object each time; the launcher
 * resolves a run's stages in place.
 */
export function stageRecord(declaration, host) {
  const { name, program, args, cwd, script, shellArgv0, durationReport, uiProjects, liveTests } =
    declaredStage(declaration);
  const { platform, node, gitBash } = recordHost(host);
  let command;
  let recordedArgs;
  if (program === "posix-shell") {
    if (platform === "win32") {
      command = gitBash;
      // Positional arguments keep every boundary; a long list pasted into the
      // command string can lose its tail on Windows.
      recordedArgs = shellArgv0 === undefined
        ? ["-c", `exec ${script}`]
        : ["-c", `exec ${script} "$@"`, shellArgv0, ...args];
    } else {
      command = "sh";
      recordedArgs = [script, ...args];
    }
  } else {
    command = program === "node" ? node : "cargo";
    recordedArgs = [...args];
  }
  return {
    name,
    command,
    args: recordedArgs,
    ...(cwd === "." ? {} : { cwd }),
    ...(durationReport === undefined ? {} : { durationReport }),
    ...(uiProjects === undefined ? {} : { uiProjects: Array.isArray(uiProjects) ? [...uiProjects] : uiProjects }),
    ...(liveTests === undefined ? {} : { liveTests: [...liveTests] }),
  };
}

/**
 * The launch plan of `declaration` on `host` ({ platform, node, gitBash, root,
 * runDir, full }), for validation before anything starts and for execution:
 *
 * - `stage`: the record the run stores (`stageRecord`).
 * - `program`: which program runs; the launcher finds its executable.
 * - `args`: the arguments that program receives, or for a `posix-shell` stage
 *   the ones its `script` receives, each one whole. Never the shell text.
 * - `cwd`: the absolute working directory, under the host's path rules.
 * - `environment`: the variables this stage adds, with their values.
 * - `rustFixtures`: present when the stage runs Rust tests: how (`budget`,
 *   through the gate's wrapper), the checkout the wrapper runs Cargo in, the
 *   wrapper as the stage names it, and Cargo's test arguments. Whether the
 *   Windows fixture directory budget applies to that checkout is not stated
 *   here: it depends on the Cargo the run resolves and on WSL interop, which
 *   the run's temporary storage setup decides (scripts/test-temp-root.mjs).
 */
export function stageLaunchPlan(declaration, host) {
  const { name, purpose, program, args, cwd, script, environment = [], rustFixtures } =
    declaredStage(declaration);
  const { platform, root, runDir, full } = recordHost(host);
  const path = platform === "win32" ? nodePath.win32 : nodePath.posix;
  for (const [key, value] of [["root", root], ["runDir", runDir]]) {
    if (!hostAbsolutePath(path, value)) {
      throw new Error(`stage host ${key} must be an absolute path on ${platform}`);
    }
  }
  return {
    name,
    purpose,
    stage: stageRecord(declaration, host),
    program,
    ...(script === undefined ? {} : { script }),
    args: [...args],
    cwd: path.resolve(root, cwd),
    environment: environment
      .filter((entry) => entry.gate !== "full" || full === true)
      .map((entry) => ({
        name: entry.name,
        value: path.join(runDir, entry.runFile),
        ...(entry.wslForward === undefined ? {} : { wslForward: entry.wslForward }),
      })),
    ...(rustFixtures === undefined ? {} : {
      rustFixtures: {
        budget: rustFixtures,
        // The wrapper changes to its own checkout and runs Cargo there, with
        // no manifest of its own among these arguments.
        repositoryRoot: path.resolve(root),
        wrapperScript: script,
        cargoTestArgs: [...args],
      },
    }),
  };
}

/**
 * `env` with a plan's variables set. Under WSL (`WSL_INTEROP` set) a variable
 * that names a path is also forwarded to Windows programs through `WSLENV`,
 * replacing any earlier forwarding of the same name. `env` is left as it was.
 */
export function applyStageEnvironment(plan, env) {
  const result = { ...env };
  for (const { name, value, wslForward } of plan.environment) {
    result[name] = value;
    if (wslForward !== undefined && result.WSL_INTEROP) {
      const forwarded = (result.WSLENV ?? "").split(":")
        .filter((item) => item && item.split("/")[0] !== name);
      result.WSLENV = [...forwarded, `${name}/${wslForward}`].join(":");
    }
  }
  return result;
}

/** The declaration a stored stage could be, going by the fields that select one. */
function candidateDeclaration(stage, uiProjects) {
  const gateStage = fullGate.find((declaration) => declaration.name === stage.name);
  if (gateStage) return gateStage;
  if (stage.name === "engram-live") return liveStageDeclaration(stage.liveTests ?? []);
  if (stage.name.startsWith(categoryPrefix) && Array.isArray(stage.uiProjects) && stage.uiProjects.length === 1 &&
      uiProjects.includes(stage.uiProjects[0])) {
    return categoryStageDeclaration({ name: stage.uiProjects[0] });
  }
  return undefined;
}

/**
 * The declaration of a stored stage, or `undefined` when the stage is not one
 * of TermAl's. A stage's name only selects which declaration to compare: the
 * stage is TermAl's when it equals, field for field, the record that
 * declaration gives on `host` ({ platform, node, gitBash, uiProjects }). Any
 * other stage, one that borrows a gate stage's name or its command included,
 * is opaque here, and so is a stage no TermAl run could have requested: a
 * live selection the launcher refuses, or a category for a project that is
 * not among `uiProjects`, the names the checkout's manifest declares (none
 * when omitted). Compare a stage as the run requested it, before the launcher
 * resolves its command and directory.
 */
export function ownedStageDeclaration(stage, host) {
  const { uiProjects = [] } = recordHost(host);
  if (!Array.isArray(uiProjects)) throw new Error("stage host uiProjects must list the checkout's UI project names");
  if (!stage || typeof stage !== "object" || typeof stage.name !== "string") return undefined;
  let candidate;
  try {
    candidate = candidateDeclaration(stage, uiProjects);
  } catch {
    // Fields that can't select a declaration select none.
    return undefined;
  }
  return candidate && isDeepStrictEqual(stageRecord(candidate, host), stage) ? candidate : undefined;
}

/**
 * The launch plan of a stored stage on `host` (the values `stageLaunchPlan`
 * and `ownedStageDeclaration` take), or `undefined` when the stage is not one
 * of TermAl's. A stage without a plan states nothing about itself here: its
 * command is its caller's, and whoever runs it reads that command.
 */
export function ownedStageLaunchPlan(stage, host) {
  const declaration = ownedStageDeclaration(stage, host);
  return declaration ? stageLaunchPlan(declaration, host) : undefined;
}
