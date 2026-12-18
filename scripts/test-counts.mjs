// Test counts for a focused launcher run.
//
// Owns: reading the wrapped test runner's own result lines from a focused
// stage's log and summing them into { passed, failed, ignored }, and the
// summary lines that report those counts. A focused run executes whatever
// follows `--`, so its exit status alone says nothing about how many tests ran;
// these counts are what lets the TermAl host credit a passing focused run from
// the run's own results.json (docs/test.md, "Which stages count as tests").
// Also owns: working out which test-thread setting a focused Rust run used, and
// its summary line. A direct `cargo test` skips scripts/test-rust.sh, so on a
// many-core host it runs far more threads than a gate (docs/test.md).
// Does not own: running the stage, the run records, or the host's credit rule
// (src/engram/check/launcher_stages.rs). Recognises libtest and complete
// native Node TAP/spec totals only; incomplete or ambiguous Node totals earn
// no counts.

import { existsSync, readFileSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join, posix as posixPath, resolve, win32 as win32Path } from "node:path";
import {
  collectCargoTargetSteps,
  convertMsysCargoSteps,
  findUnresolvedMsysCargoPath,
  findWslDirectWin32EnvConflict,
  hasCargoTestHelpFlag,
  hasCargoTestNoRunFlag,
  isUnmappedMsysPosixPath,
  isWindowsAbsolutePath,
  isWindowsDriveRelativePath,
  msysDrivePathToWindows,
  parseDirectCargoTestCommand,
  resolveWindowsTargetSteps,
} from "./test-temp-root.mjs";

/** ANSI terminal control sequences, as the launcher's own diagnostics strip them. */
// eslint-disable-next-line no-control-regex
const terminalCodes = /\u001b\[[0-9;?]*[A-Za-z]/gu;

/** libtest's per-binary summary: `test result: ok. 3 passed; 0 failed; 1 ignored; …`. */
const cargoResultLine =
  /^test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored;/u;

/**
 * The counts of every libtest summary line in `text`, summed across test
 * binaries, or `undefined` when `text` has none.
 */
export function focusedTestCounts(text) {
  const lines = text.split(/\r?\n/u).map((raw) => raw.replace(terminalCodes, "").trim());
  let counts;
  for (const raw of lines) {
    // A forced-colour runner wraps `ok` and `FAILED` in terminal codes.
    const match = cargoResultLine.exec(raw.replace(terminalCodes, "").trim());
    if (!match) continue;
    counts ??= { runner: "cargo-libtest", passed: 0, failed: 0, ignored: 0 };
    counts.passed += Number(match[1]);
    counts.failed += Number(match[2]);
    counts.ignored += Number(match[3]);
  }
  const node = nativeNodeTestCounts(lines);
  // Mixed runner summaries cannot name one focused runner's execution.
  if (counts && node.seen) return undefined;
  return counts ?? node.counts;
}

/** Exactly one complete native TAP/spec footer, with coherent safe totals.
 * Failure diagnostics may follow the footer; they are not count evidence.
 */
function nativeNodeTestCounts(lines) {
  const keys = ["tests", "suites", "pass", "fail", "cancelled", "skipped", "todo", "duration_ms"];
  const candidates = [];
  const countLine = /^(#|ℹ) (tests|suites|pass|fail|cancelled|skipped|todo|duration_ms)\b/u;
  for (let index = 0; index < lines.length; index += 1) {
    if (countLine.test(lines[index])) candidates.push(index);
  }
  if (!candidates.length) return { seen: false };
  if (candidates.length !== keys.length) return { seen: true };
  const start = candidates[0];
  const prefix = lines[start].startsWith("# ") ? "#" : "ℹ";
  const values = {};
  for (let offset = 0; offset < keys.length; offset += 1) {
    if (candidates[offset] !== start + offset) return { seen: true };
    const key = keys[offset];
    const value = new RegExp(`^${prefix} ${key} (\\d+${key === "duration_ms" ? "(?:\\.\\d+)?" : ""})$`, "u")
      .exec(lines[start + offset]);
    if (!value) return { seen: true };
    values[key] = Number(value[1]);
    if (key === "duration_ms" ? !Number.isFinite(values[key]) : !Number.isSafeInteger(values[key])) {
      return { seen: true };
    }
  }
  const failed = values.fail + values.cancelled;
  const ignored = values.skipped + values.todo;
  const total = values.pass + failed + ignored;
  if (!Number.isSafeInteger(total) || total !== values.tests) return { seen: true };
  return { seen: true, counts: { runner: "node-test", passed: values.pass, failed, ignored } };
}

/** A count as Rust parses it for libtest, or `null` where libtest would refuse it. */
function libtestThreadCount(value) {
  if (!/^\+?\d+$/u.test(String(value))) return null;
  const count = Number(value);
  return Number.isSafeInteger(count) && count > 0 ? count : null;
}

/** The harness options that consume the next argument, so it can't be read as an option. */
const harnessValueOptions = new Set(["--skip", "--logfile", "--color", "--format", "-Z", "--shuffle-seed"]);
/** Cargo's global options that consume the next argument, ahead of its subcommand. */
const cargoValueOptions = new Set(["--config", "--color", "-Z", "-C"]);

/** The arguments of a direct `cargo test`, or `undefined` for any other command. */
export function directCargoTestArguments(command, args) {
  const program = String(command).split(/[\\/]/u).pop();
  if (!/^cargo(?:\.exe)?$/iu.test(program)) return undefined;
  for (let index = 0; index < args.length; index += 1) {
    const arg = args[index];
    if (cargoValueOptions.has(arg)) index += 1;
    else if (!arg.startsWith("-") && !arg.startsWith("+")) return arg === "test" ? args.slice(index + 1) : undefined;
  }
  return undefined;
}

/** Every `--test-threads` value libtest would see among a `cargo test`'s arguments. */
function harnessThreadOptions(args) {
  const separator = args.indexOf("--");
  const harness = separator < 0 ? [] : args.slice(separator + 1);
  const values = [];
  for (let index = 0; index < harness.length; index += 1) {
    const arg = harness[index];
    if (arg === "--") break;
    if (harnessValueOptions.has(arg)) index += 1;
    else if (arg.startsWith("--test-threads=")) values.push(arg.slice("--test-threads=".length));
    else if (arg === "--test-threads") values.push(harness[index += 1]);
  }
  return values;
}

/** The values of an environment variable, under every spelling that names it here. */
function environmentValues(env, name, platform) {
  return Object.keys(env)
    .filter((key) => (platform === "win32" ? key.toUpperCase() === name : key === name))
    .map((key) => env[key]);
}

/** The text of every Cargo configuration file that applies at `cwd`. */
export function cargoConfigTexts(cwd, env = process.env) {
  const directories = [];
  for (let directory = resolve(cwd); ; directory = dirname(directory)) {
    directories.push(join(directory, ".cargo"));
    if (directory === dirname(directory)) break;
  }
  directories.push(env.CARGO_HOME ?? join(homedir(), ".cargo"));
  return directories.flatMap((directory) => ["config", "config.toml"]
    .map((name) => join(directory, name))
    .filter((path) => existsSync(path))
    .map((path) => {
      try {
        return readFileSync(path, "utf8");
      } catch {
        return "RUST_TEST_THREADS: unreadable, so it can't be ruled out";
      }
    }));
}

/** Whether argv itself runs the gate's wrapper, in a form the launcher builds. */
export function runsTestRustWrapper(args) {
  if (args[0] === "-c") return /^exec (?:\.\/)?scripts\/test-rust\.sh(?: [^;&|`$()]*)?$/u.test(args[1] ?? "");
  return /(?:^|[\\/])scripts[\\/]test-rust\.sh$/u.test(args[0] ?? "");
}

/**
 * The test-thread setting of a focused Rust stage, or `undefined` for a stage
 * that shows no sign of running libtest. It reports what the launcher can see,
 * and nothing it can't: only a direct `cargo test`, or the gate's wrapper run
 * directly, has arguments and an environment the launcher knows, so any other
 * command that runs libtest is `unknown`, and so is a setting whose effect isn't
 * certain, such as Cargo configuration that names the variable.
 * `libtest-default` means none of that set a count, so libtest chooses from the
 * parallelism it finds; `availableParallelism` is the launcher's own reading of
 * that. An aborted run prints no result line, so a direct `cargo test` counts
 * without one, and so does one that ran no test.
 */
export function focusedTestThreads({
  command, args = [], env = {}, log = "", counts, availableParallelism, platform = process.platform, cargoConfigs = [],
}) {
  const unknown = { source: "unknown", threads: null };
  const cargoSetsThreads = cargoConfigs.some((text) => text.includes("RUST_TEST_THREADS"));
  const wrapperLines = [...log.matchAll(/^Rust test gate: .*test threads=(\d+)/gmu)];
  if (wrapperLines.length) {
    // The wrapper only exports the variable: a harness option it forwards wins.
    return wrapperLines.length === 1 && runsTestRustWrapper(args) && !cargoSetsThreads &&
      !args.some((arg) => String(arg).includes("--test-threads") || String(arg).includes("--config"))
      ? { source: "scripts/test-rust.sh", threads: Number(wrapperLines[0][1]) }
      : unknown;
  }
  const cargoArgs = directCargoTestArguments(command, args);
  if (!cargoArgs) {
    return counts?.runner === "cargo-libtest" || /^running \d+ tests?$/mu.test(log) ? unknown : undefined;
  }
  const options = harnessThreadOptions(cargoArgs);
  if (options.length > 1) return unknown;
  if (options.length === 1) return { source: "--test-threads", threads: libtestThreadCount(options[0]) };
  // Cargo can set the variable itself, which the launcher's environment won't show.
  if (cargoSetsThreads || args.includes("--config") || args.some((arg) => String(arg).startsWith("--config="))) return unknown;
  const values = environmentValues(env, "RUST_TEST_THREADS", platform);
  if (values.length > 1) return unknown;
  if (values.length === 1) return { source: "RUST_TEST_THREADS", threads: libtestThreadCount(values[0]) };
  return { source: "libtest-default", threads: null, availableParallelism };
}

/** The summary lines that report focused counts; old digests remain attributed history. */
export function focusedCountSummaryLines(result) {
  const focused = result.stages?.find((stage) => stage.name === "focused");
  if (!focused) return [];
  const lines = [];
  if (focused.tests) {
    const { passed, failed, ignored } = focused.tests;
    lines.push(`tests: passed=${passed} failed=${failed} ignored=${ignored}`);
  }
  if (focused.testThreads) {
    const { source, threads, availableParallelism } = focused.testThreads;
    lines.push(
      source === "unknown"
        ? "test threads: unknown; this command's setting isn't visible to the launcher, so read it from the test process"
        : source === "libtest-default"
          ? `test threads: none set, so libtest chooses; the launcher sees ${availableParallelism} available`
          : `test threads: ${threads ?? "not a valid count"} (${source})`,
    );
  }
  if (!Object.hasOwn(result, "sourceIdBefore") && !Object.hasOwn(result, "sourceIdAfter")) {
    const fingerprint = result.after ?? result.before ?? result.expectedFingerprint;
    if (fingerprint) lines.push(`historical input fingerprint: ${fingerprint}`);
  }
  return lines;
}

function resolvePosixOrMsysPath(baseCwd, rawPath, {
  baseIsWindows = false,
  msysShell = false,
  platform = process.platform,
} = {}) {
  const raw = String(rawPath);
  const msysConverted = msysShell ? msysDrivePathToWindows(raw, platform) : undefined;
  const candidate = msysConverted ?? raw;
  if (isWindowsAbsolutePath(candidate, { allowForwardUnc: platform === "win32" && !msysShell })) {
    const winRaw = candidate.startsWith("//")
      ? `\\\\${candidate.slice(2).replaceAll("/", "\\")}`
      : candidate;
    return { windowsPath: true, path: win32Path.normalize(winRaw) };
  }
  if (baseIsWindows) {
    return { windowsPath: true, path: win32Path.resolve(baseCwd, candidate) };
  }
  return { windowsPath: false, path: posixPath.resolve(baseCwd, candidate) };
}

function isShellAssignmentToken(token) {
  return /^[A-Za-z_][A-Za-z0-9_]*=/u.test(token);
}

function isEnvAssignmentToken(token) {
  return typeof token === "string" && token.includes("=");
}

function setOwnEnvProperty(target, key, value) {
  Object.defineProperty(target, key, {
    value,
    enumerable: true,
    writable: true,
    configurable: true,
  });
}

function emptyEnvOverrides() {
  return { clear: false, unset: [], set: {} };
}

function hasEnvOverrides(overrides) {
  return Boolean(
    overrides &&
    (overrides.clear || overrides.unset.length > 0 || Object.keys(overrides.set).length > 0),
  );
}

function mergeEnvOverrides(base, extra, platform = process.platform) {
  if (!hasEnvOverrides(base)) return hasEnvOverrides(extra) ? {
    clear: extra.clear,
    unset: [...extra.unset],
    set: { ...extra.set },
  } : undefined;
  if (!hasEnvOverrides(extra)) return {
    clear: base.clear,
    unset: [...base.unset],
    set: { ...base.set },
  };
  if (extra.clear) {
    return { clear: true, unset: [...extra.unset], set: { ...extra.set } };
  }
  const mergedSet = { ...base.set };
  const mergedUnset = new Set(base.unset);
  const keyMatches = (left, right) => (
    platform === "win32" ? left.toUpperCase() === right.toUpperCase() : left === right
  );
  for (const name of extra.unset) {
    for (const existing of Object.keys(mergedSet)) {
      if (keyMatches(existing, name)) delete mergedSet[existing];
    }
    mergedUnset.add(name);
  }
  for (const [name, value] of Object.entries(extra.set)) {
    for (const existing of [...mergedUnset]) {
      if (keyMatches(existing, name)) mergedUnset.delete(existing);
    }
    for (const existing of Object.keys(mergedSet)) {
      if (existing !== name && keyMatches(existing, name)) delete mergedSet[existing];
    }
    setOwnEnvProperty(mergedSet, name, value);
  }
  return { clear: base.clear, unset: [...mergedUnset], set: mergedSet };
}

function envOverrideInfo(overrides, targetName, platform) {
  if (!overrides) return { defined: false, value: undefined };
  const upper = targetName.toUpperCase();
  const matches = (name) => (platform === "win32" ? name.toUpperCase() === upper : name === targetName);
  let foundSet = false;
  let lastValue;
  for (const [name, value] of Object.entries(overrides.set ?? {})) {
    if (matches(name)) {
      foundSet = true;
      lastValue = String(value);
    }
  }
  if (foundSet) return { defined: true, value: lastValue };
  if (overrides.clear || (overrides.unset ?? []).some(matches)) {
    return { defined: true, value: undefined };
  }
  return { defined: false, value: undefined };
}

function unwrapSimpleEnvPrefix(command, args, platform = process.platform) {
  let currentCommand = String(command);
  let currentArgs = args.map(String);
  let overrides;
  const chdirs = [];
  let unwrappedEnv = false;
  while (true) {
    const program = currentCommand.split(/[\\/]/u).pop();
    if (!/^env(?:\.exe)?$/iu.test(program)) break;
    unwrappedEnv = true;
    const step = emptyEnvOverrides();
    let stepChdir;
    let index = 0;
    let endOfOptions = false;
    let failed = false;
    while (index < currentArgs.length) {
      const arg = currentArgs[index];
      if (!endOfOptions && arg === "--") {
        endOfOptions = true;
        index += 1;
        continue;
      }
      if (!endOfOptions && arg === "--ignore-environment") {
        step.clear = true;
        index += 1;
        continue;
      }
      if (!endOfOptions && arg === "--unset") {
        if (index + 1 >= currentArgs.length) {
          failed = true;
          break;
        }
        const name = currentArgs[index + 1];
        delete step.set[name];
        step.unset.push(name);
        index += 2;
        continue;
      }
      if (!endOfOptions && arg.startsWith("--unset=")) {
        const name = arg.slice("--unset=".length);
        delete step.set[name];
        step.unset.push(name);
        index += 1;
        continue;
      }
      if (!endOfOptions && arg === "--chdir") {
        if (index + 1 >= currentArgs.length) {
          failed = true;
          break;
        }
        stepChdir = currentArgs[index + 1];
        index += 2;
        continue;
      }
      if (!endOfOptions && arg.startsWith("--chdir=")) {
        stepChdir = arg.slice("--chdir=".length);
        index += 1;
        continue;
      }
      if (!endOfOptions && arg.startsWith("-") && !arg.startsWith("--") && arg.length > 1) {
        let consumedNext = false;
        for (let charIdx = 1; charIdx < arg.length; charIdx += 1) {
          const flag = arg[charIdx];
          if (flag === "i") {
            step.clear = true;
            continue;
          }
          if (flag === "u" || flag === "C") {
            let value;
            if (charIdx + 1 < arg.length) {
              value = arg.slice(charIdx + 1);
            } else {
              if (index + 1 >= currentArgs.length) {
                failed = true;
                break;
              }
              value = currentArgs[index + 1];
              consumedNext = true;
            }
            if (flag === "u") {
              delete step.set[value];
              step.unset.push(value);
            } else {
              stepChdir = value;
            }
            break;
          }
          failed = true;
          break;
        }
        if (failed) break;
        index += consumedNext ? 2 : 1;
        continue;
      }
      if (arg === "-") {
        endOfOptions = true;
        step.clear = true;
        index += 1;
        continue;
      }
      if (!endOfOptions && arg.startsWith("-")) {
        failed = true;
        break;
      }
      if (isEnvAssignmentToken(arg)) {
        endOfOptions = true;
        const eq = arg.indexOf("=");
        if (eq > 0) {
          setOwnEnvProperty(step.set, arg.slice(0, eq), arg.slice(eq + 1));
        }
        index += 1;
        continue;
      }
      break;
    }
    if (failed || index >= currentArgs.length) return undefined;
    // Within a single `env` invocation, GNU coreutils `env` retains only the
    // last `-C`/`--chdir` operand; stacked `env` invocations apply in order.
    if (stepChdir !== undefined) chdirs.push(stepChdir);
    overrides = mergeEnvOverrides(overrides, step, platform);
    currentCommand = currentArgs[index];
    currentArgs = currentArgs.slice(index + 1);
  }
  return { command: currentCommand, args: currentArgs, envOverrides: overrides, chdirs, unwrappedEnv };
}

/**
 * Whether a stage launches a Windows `.exe` directly — as the outer
 * executable, under a recognized `env` prefix (such as
 * `env -C <checkout> cargo.exe test`), or through a recognized literal
 * single-command `sh`/`bash -c` stage executing `cargo.exe test` (including
 * inline assignments, Bash `exec [-cl] [-a name] [--]`, and inner `env`) — so
 * WSL must forward validated Windows temp paths and `WSLENV` while keeping
 * POSIX `ownerEnv` for the owner helper. Plain Linux commands (including Linux
 * `cargo`) and `scripts/test-rust.sh` wrapper stages return `false`.
 */
export function stageUsesDirectWin32Interop(stage) {
  const command = typeof stage?.command === "string" ? stage.command : "";
  if (/\.exe$/iu.test(command)) return true;
  const args = Array.isArray(stage?.args) ? stage.args : [];
  const recognized = recognizeDirectCargoStage(command, args, { platform: "linux" });
  return Boolean(recognized && /\.exe$/iu.test(recognized.command));
}

/**
 * Returns the first managed WSL temp/`WSLENV` conflict introduced by a
 * recognized `env` or single-command `sh`/`bash -c` prefix (outer `env`,
 * inline shell assignments, Bash `exec -c`, or inner `env`) on a direct Windows
 * `cargo.exe test` stage, or `undefined` for non-direct-win32 stages (including
 * Linux `cargo` and `scripts/test-rust.sh` wrapper stages) or non-conflicting
 * prefixes.
 */
export function wslDirectWin32StageEnvConflict(stage) {
  const command = typeof stage?.command === "string" ? stage.command : "";
  const args = Array.isArray(stage?.args) ? stage.args : [];
  const recognized = recognizeDirectCargoStage(command, args, { platform: "linux" });
  if (!recognized || !recognized.envOverrides || !/\.exe$/iu.test(recognized.command)) {
    return undefined;
  }
  return findWslDirectWin32EnvConflict(recognized.envOverrides);
}

/**
 * Tokenizes a single simple literal shell command string (supporting quotes,
 * backslash escapes, POSIX line continuations, standalone unquoted/double-quoted
 * `"$@"` positional expansion, a single-line trailing `#` comment, and an
 * optional simple trailing `2>&1`). Returns `undefined` for any compound shell
 * syntax, unquoted newline, multi-line comment, command substitution, variable
 * expansion, or tilde expansion so opaque `-c` scripts are left to the wrapper's
 * real-argv validation in `scripts/test-temp-root.mjs`.
 */
function parseSimpleShellTokens(commandString, positionalArgs = []) {
  const tokens = [];
  let current = "";
  let inToken = false;
  let quote = null;
  let inLeadingAssignments = true;
  let tokenHadSingleQuoteOrEscape = false;
  let tokenHadQuoteOrEscape = false;
  let tokenPositionalSpread = false;
  let tokenSawEq = false;
  let tokenHasLeadingEq = false;
  let tildeBoundary = false;
  const pushToken = () => {
    if (!inToken) return;
    if (tokenPositionalSpread && current === "$@" && !tokenHadSingleQuoteOrEscape) {
      for (const arg of positionalArgs) tokens.push(String(arg));
      inLeadingAssignments = false;
    } else {
      tokens.push(current);
      if (!tokenHasLeadingEq) {
        inLeadingAssignments = false;
      }
    }
    current = "";
    inToken = false;
    tokenHadSingleQuoteOrEscape = false;
    tokenHadQuoteOrEscape = false;
    tokenPositionalSpread = false;
    tokenSawEq = false;
    tokenHasLeadingEq = false;
    tildeBoundary = false;
  };
  for (let index = 0; index < commandString.length; index += 1) {
    const ch = commandString[index];
    if (quote === "'") {
      if (ch === "'") {
        quote = null;
      } else {
        current += ch;
      }
      continue;
    }
    if (quote === "\"") {
      if (ch === "\"") {
        quote = null;
      } else if (ch === "\\" && index + 1 < commandString.length) {
        const next = commandString[index + 1];
        if (next === "\n") {
          index += 1;
        } else if (next === "\r" && commandString[index + 2] === "\n") {
          index += 2;
        } else if (/["\\$`]/u.test(next)) {
          tokenHadSingleQuoteOrEscape = true;
          current += next;
          index += 1;
        } else {
          current += ch;
        }
      } else if (ch === "$") {
        // Only standalone `"$@"` (exact entire token) is expanded statically.
        if (current === "" && !tokenHadSingleQuoteOrEscape && commandString[index + 1] === "@" && commandString[index + 2] === "\"") {
          const afterClose = commandString[index + 3];
          if (afterClose === undefined || afterClose === " " || afterClose === "\t" || afterClose === "\r") {
            current = "$@";
            tokenPositionalSpread = true;
            index += 1;
            continue;
          }
        }
        return undefined;
      } else if (ch === "`") {
        return undefined;
      } else {
        current += ch;
      }
      continue;
    }
    if (ch === "\n") return undefined;
    if (ch === "\r" && commandString[index + 1] === "\n") return undefined;
    if (ch === "#" && !inToken) {
      if (commandString.slice(index).includes("\n")) return undefined;
      break;
    }
    if (!inToken && ch === "2" && /^2>&1[ \t]*(?:#[^\r\n]*)?$/u.test(commandString.slice(index))) {
      break;
    }
    if (ch === " " || ch === "\t" || ch === "\r") {
      pushToken();
      continue;
    }
    if (ch === "'") {
      quote = "'";
      inToken = true;
      tokenHadSingleQuoteOrEscape = true;
      tokenHadQuoteOrEscape = true;
      tildeBoundary = false;
      continue;
    }
    if (ch === "\"") {
      quote = "\"";
      inToken = true;
      tokenHadQuoteOrEscape = true;
      tildeBoundary = false;
      continue;
    }
    if (ch === "\\") {
      if (index + 1 >= commandString.length) return undefined;
      const next = commandString[index + 1];
      if (next === "\n") {
        index += 1;
        continue;
      }
      if (next === "\r" && commandString[index + 2] === "\n") {
        index += 2;
        continue;
      }
      tokenHadSingleQuoteOrEscape = true;
      tokenHadQuoteOrEscape = true;
      current += next;
      index += 1;
      inToken = true;
      tildeBoundary = false;
      continue;
    }
    if (ch === "~" && (!inToken || tildeBoundary)) {
      return undefined;
    }
    if (ch === "$") {
      return undefined;
    }
    if (/[;&|`()<>{}]/u.test(ch)) return undefined;
    if (/[\[\]*?]/u.test(ch) && !(inLeadingAssignments && tokenHasLeadingEq)) return undefined;
    let openedTildeBoundary = false;
    if (!tokenSawEq && ch === "=") {
      tokenSawEq = true;
      if (inLeadingAssignments && inToken && !tokenHadQuoteOrEscape && /^[A-Za-z_][A-Za-z0-9_]*$/u.test(current)) {
        tokenHasLeadingEq = true;
        openedTildeBoundary = true;
      }
    } else if (tokenHasLeadingEq && ch === ":") {
      openedTildeBoundary = true;
    }
    current += ch;
    inToken = true;
    tildeBoundary = openedTildeBoundary;
  }
  if (quote !== null) return undefined;
  pushToken();
  return tokens;
}

function isPosixShellProgram(command) {
  const program = String(command).split(/[\\/]/u).pop();
  return /^(?:sh|bash|dash|ash|zsh|ksh)(?:\.exe)?$/iu.test(program);
}

function supportsBashExecOptions(command, platform) {
  const program = String(command).split(/[\\/]/u).pop();
  if (/^bash(?:\.exe)?$/iu.test(program)) return true;
  if (platform === "win32" && /^sh(?:\.exe)?$/iu.test(program)) return true;
  return false;
}

function isTestRustScriptPath(path) {
  return /(?:^|[\\/])test-rust\.sh$/iu.test(String(path));
}

function isBareCommandName(path) {
  return !/[\\/]/u.test(String(path));
}

function resolveWrapperScriptRepoRoot(stageBaseCwd, scriptPath, stageBaseIsWindows = false, platform = process.platform) {
  const resolved = resolvePosixOrMsysPath(stageBaseCwd, scriptPath, {
    baseIsWindows: stageBaseIsWindows,
    msysShell: true,
    platform,
  });
  if (resolved.windowsPath) {
    return { windowsPath: true, path: win32Path.dirname(win32Path.dirname(resolved.path)) };
  }
  return { windowsPath: false, path: posixPath.dirname(posixPath.dirname(resolved.path)) };
}

const simpleShellShortFlags = new Set(["a", "b", "C", "e", "f", "h", "i", "l", "m", "n", "u", "v", "x"]);
const bashLongStartupFlags = new Set(["--noprofile", "--norc", "--login", "--posix"]);

function findPosixShellScriptArg(args, { allowBashLongOptions = false } = {}) {
  let noExec = false;
  let sawPhysical = false;
  let sawShortOption = false;
  let sawC = false;
  let sawS = false;
  let cArgIndex = -1;
  let scriptIndex = -1;
  for (let index = 0; index < args.length; index += 1) {
    const arg = String(args[index]);
    if (arg === "--" || arg === "-") {
      if (sawC) {
        if (index + 1 < args.length) cArgIndex = index + 1;
      } else if (!sawS && index + 1 < args.length) {
        scriptIndex = index + 1;
      }
      break;
    }
    if (arg === "--noexec") {
      noExec = true;
      continue;
    }
    if (allowBashLongOptions && !sawShortOption && bashLongStartupFlags.has(arg)) {
      continue;
    }
    if (arg.startsWith("--")) {
      // Unknown long option (such as `--rcfile`) may consume the next argument.
      return { unknownOption: true, noExec: false, sawS };
    }
    if (arg === "-o" || arg === "+o") {
      sawShortOption = true;
      const optionName = String(args[index + 1] ?? "");
      if (arg === "-o" && optionName === "noexec") noExec = true;
      if (arg === "+o" && optionName === "noexec") noExec = false;
      if (arg === "-o" && optionName === "physical") sawPhysical = true;
      if (arg === "+o" && optionName === "physical") sawPhysical = false;
      index += 1;
      continue;
    }
    if (arg.startsWith("-") && arg.length > 1) {
      sawShortOption = true;
      const flags = arg.slice(1);
      for (const flag of flags) {
        if (flag === "c") {
          sawC = true;
        } else if (flag === "s") {
          sawS = true;
        } else if (flag === "n") {
          noExec = true;
        } else if (allowBashLongOptions && flag === "P") {
          sawPhysical = true;
        } else if (flag === "o") {
          // Only valid at the end of a combined short-flag group.
          if (flags.indexOf("o") !== flags.length - 1) return { unknownOption: true, noExec: false, sawS };
        } else if (!simpleShellShortFlags.has(flag)) {
          // Unknown short option (such as `-O extglob`) may consume an argument.
          return { unknownOption: true, noExec: false, sawS };
        }
      }
      if (flags.endsWith("o")) {
        const optionName = String(args[index + 1] ?? "");
        if (optionName === "noexec") noExec = true;
        if (optionName === "physical") sawPhysical = true;
        index += 1;
      }
      continue;
    }
    if (arg.startsWith("+") && arg.length > 1) {
      sawShortOption = true;
      const flags = arg.slice(1);
      for (const flag of flags) {
        if (flag === "n") {
          noExec = false;
        } else if (flag === "s") {
          sawS = false;
        } else if (allowBashLongOptions && flag === "P") {
          sawPhysical = false;
        } else if (flag === "o") {
          if (flags.indexOf("o") !== flags.length - 1) return { unknownOption: true, noExec: false, sawS };
        } else if (!simpleShellShortFlags.has(flag)) {
          return { unknownOption: true, noExec: false, sawS };
        }
      }
      if (flags.endsWith("o")) {
        const optionName = String(args[index + 1] ?? "");
        if (optionName === "noexec") noExec = false;
        if (optionName === "physical") sawPhysical = false;
        index += 1;
      }
      continue;
    }
    if (sawC) {
      cArgIndex = index;
    } else if (!sawS) {
      scriptIndex = index;
    }
    break;
  }
  return { noExec, sawC, sawS, cArgIndex, scriptIndex, sawPhysical, unknownOption: false };
}

function applyChdirs(baseCwd, baseIsWindows, chdirs, { msysShell, platform }) {
  let cwd = baseCwd;
  let isWindows = baseIsWindows;
  const resolvedSteps = [];
  for (const dir of chdirs) {
    const raw = String(dir);
    if (platform === "win32" && msysShell) {
      if (!raw) {
        return {
          cwd,
          isWindows,
          unresolvedEnvChdir: { target: raw, base: cwd, reason: "empty env -C working directory operand" },
        };
      }
      const msysConverted = msysDrivePathToWindows(raw, platform);
      if (msysConverted !== undefined) {
        cwd = msysConverted;
        isWindows = true;
        resolvedSteps.push(cwd);
        continue;
      }
      if (raw.startsWith("/") && !raw.startsWith("//")) {
        return {
          cwd,
          isWindows,
          unresolvedEnvChdir: {
            target: raw,
            base: cwd,
            reason: "cannot unambiguously translate MSYS POSIX path on Windows",
          },
        };
      }
      if (isWindowsDriveRelativePath(raw)) {
        const targetDrive = raw[0].toUpperCase();
        const cwdDrive = /^([a-zA-Z]):[\\/]/u.exec(cwd)?.[1]?.toUpperCase();
        if (!cwdDrive || cwdDrive !== targetDrive) {
          return {
            cwd,
            isWindows: true,
            unresolvedDriveRelative: { target: raw, base: cwd },
          };
        }
        cwd = win32Path.resolve(cwd, raw.slice(2).replaceAll("/", "\\"));
        isWindows = true;
        resolvedSteps.push(cwd);
        continue;
      }
    }
    const next = resolvePosixOrMsysPath(cwd, raw, {
      baseIsWindows: isWindows,
      msysShell,
      platform,
    });
    cwd = next.path;
    isWindows = next.windowsPath;
    resolvedSteps.push(cwd);
  }
  return { cwd, isWindows, ...(resolvedSteps.length > 0 ? { resolvedSteps } : {}) };
}

function parseExecutableTestRustWrapper(
  command,
  args,
  stageBaseCwd,
  stageBaseIsWindows = false,
  platform = process.platform,
  depth = 0,
  inheritedPosixChdirs = [],
  inheritedWin32EnvState,
) {
  if (depth > 2) return undefined;
  const envUnwrapped = unwrapSimpleEnvPrefix(command, args, platform);
  if (!envUnwrapped) return undefined;
  let effectiveCommand = envUnwrapped.command;
  let effectiveArgs = envUnwrapped.args;
  let envOverrides = envUnwrapped.envOverrides;
  const deferPosixChdirs = platform !== "win32" && !stageBaseIsWindows;
  let posixChdirs = [...inheritedPosixChdirs];
  let effectiveCwd = stageBaseCwd;
  let effectiveCwdIsWindows = stageBaseIsWindows;
  let unresolvedEnvChdir = inheritedWin32EnvState?.unresolvedEnvChdir;
  let unresolvedEnvDriveRelative = inheritedWin32EnvState?.unresolvedEnvDriveRelative;
  const envChdirDirs = [...(inheritedWin32EnvState?.envChdirDirs ?? [])];
  const applyWinWrapperChdirs = (chdirs) => {
    if (chdirs.length === 0) return;
    const cwdState = applyChdirs(effectiveCwd, effectiveCwdIsWindows, chdirs, {
      msysShell: true,
      platform,
    });
    effectiveCwd = cwdState.cwd;
    effectiveCwdIsWindows = cwdState.isWindows;
    if (!unresolvedEnvChdir && !unresolvedEnvDriveRelative) {
      if (cwdState.resolvedSteps) envChdirDirs.push(...cwdState.resolvedSteps);
      if (cwdState.unresolvedEnvChdir) unresolvedEnvChdir = cwdState.unresolvedEnvChdir;
      if (cwdState.unresolvedDriveRelative) unresolvedEnvDriveRelative = cwdState.unresolvedDriveRelative;
    }
  };
  if (deferPosixChdirs) {
    if (envUnwrapped.chdirs.length > 0) posixChdirs.push(...envUnwrapped.chdirs);
  } else {
    applyWinWrapperChdirs(envUnwrapped.chdirs);
  }

  const buildWrapperResult = (scriptPath, cargoArgs, { barePathLookup = false } = {}) => {
    const winEnvMeta = {
      ...(platform === "win32" && envChdirDirs.length > 0 ? { fromEnvChdir: true, envChdirDirs } : {}),
      ...(unresolvedEnvChdir ? { unresolvedEnvChdir } : {}),
      ...(unresolvedEnvDriveRelative ? { unresolvedEnvDriveRelative } : {}),
    };
    if (barePathLookup) {
      return {
        barePathLookup: true,
        scriptRepoRoot: { windowsPath: effectiveCwdIsWindows, path: effectiveCwd },
        cargoArgs,
        ...(posixChdirs.length > 0 ? { posixChdirsBase: effectiveCwd, posixChdirs } : {}),
        ...winEnvMeta,
        ...(hasEnvOverrides(envOverrides) ? { envOverrides } : {}),
      };
    }
    if (posixChdirs.length > 0) {
      if (isWindowsAbsolutePath(String(scriptPath), { allowForwardUnc: false })) {
        return {
          scriptRepoRoot: resolveWrapperScriptRepoRoot(effectiveCwd, scriptPath, effectiveCwdIsWindows, platform),
          cargoArgs,
          posixChdirsBase: effectiveCwd,
          posixChdirs,
          ...winEnvMeta,
          ...(hasEnvOverrides(envOverrides) ? { envOverrides } : {}),
        };
      }
      return {
        scriptRepoRoot: { windowsPath: false, path: effectiveCwd },
        cargoArgs,
        posixChdirs,
        wrapperScriptPath: String(scriptPath),
        ...winEnvMeta,
        ...(hasEnvOverrides(envOverrides) ? { envOverrides } : {}),
      };
    }
    const rawScriptPath = String(scriptPath);
    if (
      platform !== "win32" &&
      !effectiveCwdIsWindows &&
      !rawScriptPath.startsWith("/") &&
      !isWindowsAbsolutePath(rawScriptPath, { allowForwardUnc: false })
    ) {
      return {
        scriptRepoRoot: { windowsPath: false, path: effectiveCwd },
        cargoArgs,
        wrapperScriptPath: rawScriptPath,
        ...winEnvMeta,
        ...(hasEnvOverrides(envOverrides) ? { envOverrides } : {}),
      };
    }
    return {
      scriptRepoRoot: resolveWrapperScriptRepoRoot(effectiveCwd, scriptPath, effectiveCwdIsWindows, platform),
      cargoArgs,
      ...winEnvMeta,
      ...(hasEnvOverrides(envOverrides) ? { envOverrides } : {}),
    };
  };

  if (isTestRustScriptPath(effectiveCommand)) {
    return buildWrapperResult(effectiveCommand, effectiveArgs, {
      barePathLookup: isBareCommandName(effectiveCommand),
    });
  }
  if (!isPosixShellProgram(effectiveCommand)) return undefined;
  const { noExec, sawC, cArgIndex, scriptIndex, sawPhysical, unknownOption } = findPosixShellScriptArg(effectiveArgs, {
    allowBashLongOptions: supportsBashExecOptions(effectiveCommand, platform),
  });
  if (noExec) return { syntaxOnly: true };
  if (unknownOption) return undefined;
  if (sawC) {
    if (cArgIndex < 0 || cArgIndex >= effectiveArgs.length) return undefined;
    const tokens = parseSimpleShellTokens(String(effectiveArgs[cArgIndex]), effectiveArgs.slice(cArgIndex + 2));
    if (!tokens || tokens.length === 0) return undefined;
    let start = 0;
    const inlineAssigns = emptyEnvOverrides();
    while (start < tokens.length && isShellAssignmentToken(tokens[start])) {
      const eq = tokens[start].indexOf("=");
      setOwnEnvProperty(inlineAssigns.set, tokens[start].slice(0, eq), tokens[start].slice(eq + 1));
      start += 1;
    }
    if (start >= tokens.length) return undefined;
    let execClearEnv = false;
    if (tokens[start] === "exec") {
      start += 1;
      if (supportsBashExecOptions(effectiveCommand, platform)) {
        while (start < tokens.length) {
          const opt = tokens[start];
          if (opt === "--") {
            start += 1;
            break;
          }
          if (!opt.startsWith("-") || opt === "-") {
            break;
          }
          if (opt.startsWith("--")) {
            return undefined;
          }
          let consumedNext = false;
          for (let charIdx = 1; charIdx < opt.length; charIdx += 1) {
            const flag = opt[charIdx];
            if (flag === "c") {
              execClearEnv = true;
            } else if (flag === "l") {
              continue;
            } else if (flag === "a") {
              if (charIdx + 1 < opt.length) {
                break;
              }
              if (start + 1 >= tokens.length) {
                return undefined;
              }
              consumedNext = true;
              break;
            } else {
              return undefined;
            }
          }
          start += consumedNext ? 2 : 1;
        }
      }
      if (start >= tokens.length) return undefined;
    }
    envOverrides = mergeEnvOverrides(envOverrides, inlineAssigns, platform);
    if (execClearEnv) {
      envOverrides = mergeEnvOverrides(envOverrides, { clear: true, unset: [], set: {} }, platform);
    }
    let innerCommand = tokens[start];
    let innerArgs = tokens.slice(start + 1);
    const innerEnv = unwrapSimpleEnvPrefix(innerCommand, innerArgs, platform);
    if (!innerEnv) return undefined;
    if (innerEnv.command !== innerCommand || innerEnv.args.length !== innerArgs.length) {
      innerCommand = innerEnv.command;
      innerArgs = innerEnv.args;
      envOverrides = mergeEnvOverrides(envOverrides, innerEnv.envOverrides, platform);
      if (platform !== "win32" && !effectiveCwdIsWindows) {
        if (innerEnv.chdirs.length > 0) posixChdirs.push(...innerEnv.chdirs);
      } else {
        applyWinWrapperChdirs(innerEnv.chdirs);
      }
    }
    if (!isTestRustScriptPath(innerCommand)) {
      if (isPosixShellProgram(innerCommand)) {
        const nested = parseExecutableTestRustWrapper(
          innerCommand,
          innerArgs,
          effectiveCwd,
          effectiveCwdIsWindows,
          platform,
          depth + 1,
          posixChdirs,
          { envChdirDirs, unresolvedEnvChdir, unresolvedEnvDriveRelative },
        );
        if (nested) {
          if (nested.syntaxOnly) return nested;
          if (nested.directCargo) {
            const merged = mergeEnvOverrides(envOverrides, nested.directCargo.envOverrides, platform);
            return {
              directCargo: {
                ...nested.directCargo,
                ...(hasEnvOverrides(merged) ? { envOverrides: merged } : {}),
              },
            };
          }
          if (sawPhysical) return undefined;
          const merged = mergeEnvOverrides(envOverrides, nested.envOverrides, platform);
          return {
            ...nested,
            ...(hasEnvOverrides(merged) ? { envOverrides: merged } : {}),
          };
        }
      }
      const parsedCargo = parseDirectCargoTestCommand(innerCommand, innerArgs);
      if (parsedCargo) {
        return {
          directCargo: {
            command: innerCommand,
            args: innerArgs,
            parsedCargo,
            cwd: effectiveCwd,
            cwdIsWindows: effectiveCwdIsWindows,
            ...(posixChdirs.length > 0 ? { posixChdirs } : {}),
            ...(platform === "win32" && envChdirDirs.length > 0 ? { envChdirDirs } : {}),
            ...(unresolvedEnvChdir ? { unresolvedEnvChdir } : {}),
            ...(unresolvedEnvDriveRelative ? { unresolvedEnvDriveRelative } : {}),
            ...(hasEnvOverrides(envOverrides) ? { envOverrides } : {}),
            fromShell: true,
          },
        };
      }
      return undefined;
    }
    if (sawPhysical) return undefined;
    return buildWrapperResult(innerCommand, innerArgs, {
      barePathLookup: isBareCommandName(innerCommand),
    });
  }
  if (sawPhysical) return undefined;
  if (scriptIndex >= 0 && isTestRustScriptPath(effectiveArgs[scriptIndex])) {
    return buildWrapperResult(effectiveArgs[scriptIndex], effectiveArgs.slice(scriptIndex + 1), {
      barePathLookup: isBareCommandName(effectiveArgs[scriptIndex]),
    });
  }
  return undefined;
}

function recognizeDirectCargoStage(
  command,
  args,
  {
    stageBaseCwd = "",
    stageBaseIsWindows = false,
    platform = process.platform,
    parsedWrapper,
    envUnwrapped,
  } = {},
) {
  const wrapper = parsedWrapper !== undefined
    ? parsedWrapper
    : parseExecutableTestRustWrapper(command, args, stageBaseCwd, stageBaseIsWindows, platform);
  if (wrapper?.directCargo) {
    return wrapper.directCargo;
  }
  if (wrapper) {
    return undefined;
  }
  const unwrapped = envUnwrapped !== undefined ? envUnwrapped : unwrapSimpleEnvPrefix(command, args, platform);
  const cargoCommand = unwrapped ? unwrapped.command : command;
  const cargoRawArgs = unwrapped ? unwrapped.args : args;
  const parsedCargo = parseDirectCargoTestCommand(cargoCommand, cargoRawArgs);
  if (!parsedCargo) {
    return undefined;
  }
  return {
    command: cargoCommand,
    args: cargoRawArgs,
    parsedCargo,
    envUnwrapped: unwrapped,
    ...(hasEnvOverrides(unwrapped?.envOverrides) ? { envOverrides: unwrapped.envOverrides } : {}),
    fromShell: false,
  };
}

const posixShellValueOptions = new Set(["-o", "+o", "-O", "+O", "--rcfile", "--init-file"]);

function hasPosixShellNonScriptFileFlag(args) {
  let stdinMode = false;
  for (let index = 0; index < args.length; index += 1) {
    const arg = String(args[index]);
    if (arg === "--") return stdinMode;
    if (posixShellValueOptions.has(arg)) {
      index += 1;
      continue;
    }
    if (arg.startsWith("--")) continue;
    if (arg.startsWith("-") && arg.length > 1) {
      const flags = arg.slice(1);
      if (flags.includes("c")) return true;
      if (flags.includes("s")) stdinMode = true;
      if (flags.endsWith("o") || flags.endsWith("O")) index += 1;
      continue;
    }
    if (arg.startsWith("+") && arg.length > 1) {
      const flags = arg.slice(1);
      if (flags.includes("s")) stdinMode = false;
      if (flags.endsWith("o") || flags.endsWith("O")) index += 1;
      continue;
    }
    // First non-option token is a script filename unless `-s` selected stdin.
    return stdinMode;
  }
  return stdinMode;
}

function fallbackHasTestRustScriptArg(command, args, shellScriptArg) {
  if (isPosixShellProgram(command)) {
    if (
      shellScriptArg?.noExec ||
      shellScriptArg?.sawC ||
      shellScriptArg?.sawS ||
      hasPosixShellNonScriptFileFlag(args)
    ) {
      return false;
    }
    if (typeof shellScriptArg?.scriptIndex === "number") {
      return shellScriptArg.scriptIndex >= 0 &&
        args.slice(shellScriptArg.scriptIndex).some((arg) => isTestRustScriptPath(arg));
    }
    return args.some((arg) => isTestRustScriptPath(arg));
  }
  for (let index = 0; index < args.length; index += 1) {
    const arg = String(args[index]);
    if (isPosixShellProgram(arg) && hasPosixShellNonScriptFileFlag(args.slice(index + 1))) {
      return false;
    }
    if (isTestRustScriptPath(arg)) return true;
  }
  return false;
}

function buildDirectCargoTarget(
  baseCwd,
  baseIsWindows,
  steps,
  hasExplicitManifest,
  {
    isWin32Cargo,
    platform,
    posixChdirs,
    fromEnvChdir = false,
    envChdirDirs,
    unresolvedEnvChdir,
    unresolvedEnvDriveRelative,
    unresolvedMsysCargoPath,
    envOverrides,
  },
) {
  const win32Dialect = platform === "win32" || isWin32Cargo;
  if (!win32Dialect) {
    let cwd = baseCwd;
    for (const step of steps) {
      cwd = step.kind === "manifest"
        ? posixPath.dirname(posixPath.resolve(cwd, step.value))
        : posixPath.resolve(cwd, step.value);
    }
    return {
      windowsPath: false,
      path: cwd,
      findManifestUpward: !hasExplicitManifest,
      stageKind: "direct",
    };
  }
  const stageKind = isWin32Cargo ? "direct-win32" : "direct";
  const envOverridesMeta = hasEnvOverrides(envOverrides) ? { envOverrides } : {};
  if (unresolvedEnvChdir) {
    return {
      windowsPath: true,
      path: unresolvedEnvChdir.target,
      unresolvedEnvChdir,
      fromEnvChdir: true,
      ...envOverridesMeta,
      findManifestUpward: !hasExplicitManifest,
      stageKind,
    };
  }
  if (unresolvedEnvDriveRelative) {
    return {
      windowsPath: true,
      path: unresolvedEnvDriveRelative.target,
      unresolvedEnvDriveRelative,
      unresolvedDriveRelative: unresolvedEnvDriveRelative,
      fromEnvChdir: true,
      ...envOverridesMeta,
      findManifestUpward: !hasExplicitManifest,
      stageKind,
    };
  }
  const hasPosixChdirs = Array.isArray(posixChdirs) && posixChdirs.length > 0;
  const hasEnvChdirDirs = Array.isArray(envChdirDirs) && envChdirDirs.length > 0;
  if (steps.length === 0) {
    return {
      windowsPath: baseIsWindows,
      path: baseCwd,
      ...(hasPosixChdirs ? { posixChdirs } : {}),
      ...(fromEnvChdir ? { fromEnvChdir: true } : {}),
      ...(hasEnvChdirDirs ? { envChdirDirs } : {}),
      ...envOverridesMeta,
      findManifestUpward: !hasExplicitManifest,
      stageKind,
    };
  }
  // Resolve statically only when the base cwd is already Windows or the very
  // first step resets to an absolute Windows/UNC path, so earlier `-C` steps
  // are never dropped before an absolute `--manifest-path`.
  const firstStepAbsolute = isWindowsAbsolutePath(steps[0].value, { allowForwardUnc: true });
  if (baseIsWindows || firstStepAbsolute) {
    const startBase = firstStepAbsolute ? undefined : baseCwd;
    const resolved = resolveWindowsTargetSteps(startBase, steps);
    if (resolved.unresolvedDriveRelative) {
      return {
        windowsPath: true,
        path: resolved.unresolvedDriveRelative.target,
        ...(hasPosixChdirs ? { posixChdirsBase: baseCwd, posixChdirs } : {}),
        ...(fromEnvChdir ? { fromEnvChdir: true } : {}),
        ...(hasEnvChdirDirs ? { envChdirDirs } : {}),
        ...(unresolvedMsysCargoPath ? { unresolvedMsysCargoPath } : {}),
        ...envOverridesMeta,
        findManifestUpward: !hasExplicitManifest,
        unresolvedDriveRelative: resolved.unresolvedDriveRelative,
        stageKind,
      };
    }
    return {
      windowsPath: true,
      path: resolved.path,
      ...(resolved.intermediateChdirs ? { intermediateChdirs: resolved.intermediateChdirs } : {}),
      ...(hasPosixChdirs ? { posixChdirsBase: baseCwd, posixChdirs } : {}),
      ...(fromEnvChdir ? { fromEnvChdir: true } : {}),
      ...(hasEnvChdirDirs ? { envChdirDirs } : {}),
      ...(unresolvedMsysCargoPath ? { unresolvedMsysCargoPath } : {}),
      ...envOverridesMeta,
      findManifestUpward: !hasExplicitManifest,
      stageKind,
    };
  }
  // Under WSL with a POSIX stage cwd and relative/rooted/drive-relative Win32
  // arguments, translate the stage cwd to Windows first in prepareLauncherTestTemp
  // and resolve all ordered Win32 steps there before mapping back for inspection.
  return {
    windowsPath: true,
    path: steps[steps.length - 1].value,
    windowsBasePosixCwd: baseCwd,
    ...(hasPosixChdirs ? { posixChdirs } : {}),
    ...(fromEnvChdir ? { fromEnvChdir: true } : {}),
    ...(hasEnvChdirDirs ? { envChdirDirs } : {}),
    ...envOverridesMeta,
    windowsSteps: steps,
    findManifestUpward: !hasExplicitManifest,
    stageKind,
  };
}

function buildWrapperManifestTarget(
  scriptRoot,
  manifestPath,
  platform,
  { posixChdirs, posixChdirsBase, wrapperScriptPath, findManifestUpward = false } = {},
) {
  const hasPosixChdirs = Array.isArray(posixChdirs) && posixChdirs.length > 0;
  if (!manifestPath) {
    return {
      ...scriptRoot,
      ...(hasPosixChdirs ? {
        ...(posixChdirsBase ? { posixChdirsBase } : {}),
        posixChdirs,
      } : {}),
      ...(wrapperScriptPath ? { wrapperScriptPath } : {}),
      findManifestUpward: Boolean(findManifestUpward),
    };
  }
  const step = [{ kind: "manifest", value: manifestPath }];
  if (scriptRoot.windowsPath || isWindowsAbsolutePath(manifestPath, { allowForwardUnc: true })) {
    const resolved = resolveWindowsTargetSteps(scriptRoot.windowsPath ? scriptRoot.path : undefined, step);
    if (resolved.unresolvedDriveRelative) {
      return {
        windowsPath: true,
        path: resolved.unresolvedDriveRelative.target,
        ...(hasPosixChdirs ? {
          posixChdirsBase: posixChdirsBase ?? scriptRoot.path,
          posixChdirs,
        } : {}),
        ...(wrapperScriptPath ? { wrapperScriptPath } : {}),
        findManifestUpward: false,
        unresolvedDriveRelative: resolved.unresolvedDriveRelative,
      };
    }
    return {
      windowsPath: true,
      path: resolved.path,
      ...(hasPosixChdirs ? {
        posixChdirsBase: posixChdirsBase ?? scriptRoot.path,
        posixChdirs,
      } : {}),
      ...(wrapperScriptPath ? { wrapperScriptPath } : {}),
      findManifestUpward: false,
    };
  }
  return {
    windowsPath: true,
    path: manifestPath,
    windowsBasePosixCwd: scriptRoot.path,
    ...(hasPosixChdirs ? { posixChdirs } : {}),
    ...(wrapperScriptPath ? { wrapperScriptPath } : {}),
    windowsSteps: step,
    findManifestUpward: false,
  };
}

/**
 * Determines the Windows Rust fixture directory budget mode and targeted
 * checkout roots for a launcher request before Cargo starts.
 *
 * `stagePlans` holds, by stage position, the launch plan of each stage TermAl
 * declared (scripts/test-stage-plan.mjs). Such a stage states its own Rust
 * fixture needs: its command and arguments are not read. Every other stage,
 * and every stage when no plans are given, goes through command recognition.
 */
export function windowsFixtureBudgetPlan(request, platform = process.platform, { stagePlans } = {}) {
  let mode = false;
  let hasDirectWin32 = false;
  const repositoryRoots = [];
  const wrapperInteropRoots = [];
  const directTempStages = [];
  const seen = new Set();
  const seenInterop = new Set();
  const seenDirectTemp = new Set();
  const addDirectTempStage = (entry) => {
    const key = JSON.stringify([
      Boolean(entry.isWin32Cargo),
      hasEnvOverrides(entry.envOverrides) ? entry.envOverrides : null,
    ]);
    if (seenDirectTemp.has(key)) return;
    seenDirectTemp.add(key);
    directTempStages.push(entry);
  };
  const addRoot = (entry) => {
    const key = JSON.stringify([
      entry.stageKind ?? null,
      Boolean(entry.windowsPath),
      Boolean(entry.findManifestUpward),
      Boolean(entry.barePathLookup),
      Boolean(entry.skipRepositoryBudgetCheck),
      entry.path ?? null,
      entry.windowsBasePosixCwd ?? null,
      entry.posixChdirsBase ?? null,
      entry.posixChdirs ?? null,
      entry.wrapperScriptPath ?? null,
      entry.windowsSteps ?? null,
      entry.intermediateChdirs ?? null,
      entry.envChdirDirs ?? null,
      Boolean(entry.fromEnvChdir),
      entry.unresolvedEnvChdir ?? null,
      entry.unresolvedEnvDriveRelative ?? null,
      entry.unresolvedMsysCargoPath ?? null,
      entry.unresolvedDriveRelative ?? null,
      entry.interopRoot ?? null,
      Boolean(entry.interopRootWindows),
      entry.msysBaseCwd ?? null,
      entry.msysCargoSteps ?? null,
      hasEnvOverrides(entry.envOverrides) ? entry.envOverrides : null,
    ]);
    if (seen.has(key)) return;
    seen.add(key);
    repositoryRoots.push(entry);
  };
  const addWrapperInteropRoot = (entry) => {
    const key = JSON.stringify([
      Boolean(entry.windowsPath),
      Boolean(entry.barePathLookup),
      entry.path ?? null,
      entry.posixChdirsBase ?? null,
      entry.posixChdirs ?? null,
      entry.wrapperScriptPath ?? null,
      hasEnvOverrides(entry.envOverrides) ? entry.envOverrides : null,
    ]);
    if (seenInterop.has(key)) return;
    seenInterop.add(key);
    wrapperInteropRoots.push(entry);
  };
  // A declared Rust stage runs the gate's wrapper from its checkout: the same
  // entries command recognition gives for that wrapper named from the root.
  const addDeclaredWrapper = ({ repositoryRoot, wrapperScript }) => {
    mode = "wrapper";
    const windowsPath = platform === "win32";
    // Off Windows the temp setup resolves the wrapper's checkout through the
    // script path itself (scripts/test-temp-root.mjs).
    const scriptPath = windowsPath ? {} : { wrapperScriptPath: wrapperScript };
    addWrapperInteropRoot({ windowsPath, path: repositoryRoot, ...scriptPath });
    addRoot({
      windowsPath,
      path: repositoryRoot,
      ...scriptPath,
      findManifestUpward: true,
      stageKind: "wrapper",
      interopRoot: repositoryRoot,
      ...(windowsPath ? { interopRootWindows: true } : {}),
    });
  };
  const rootIsWindows = platform === "win32" || isWindowsAbsolutePath(String(request.root ?? ""));
  for (const [index, stage] of (request.stages ?? []).entries()) {
    const declared = stagePlans?.[index];
    if (declared) {
      if (declared.rustFixtures?.budget === "wrapper") addDeclaredWrapper(declared.rustFixtures);
      continue;
    }
    // Command recognition, for a stage TermAl did not declare.
    const command = typeof stage.command === "string" ? stage.command : "";
    const args = Array.isArray(stage.args) ? stage.args : [];
    const stageBase = typeof stage.cwd === "string" && stage.cwd
      ? resolvePosixOrMsysPath(request.root, stage.cwd, {
        baseIsWindows: rootIsWindows,
        msysShell: false,
        platform,
      })
      : { windowsPath: rootIsWindows, path: request.root };
    const namedWrapperStage = stage.name === "rust-tests" || stage.name === "engram-live";
    const parsedWrapper = parseExecutableTestRustWrapper(
      command,
      args,
      stageBase.path,
      stageBase.windowsPath,
      platform,
    );
    if (parsedWrapper && !parsedWrapper.syntaxOnly && !parsedWrapper.directCargo) {
      mode = "wrapper";
      const scriptRoot = parsedWrapper.scriptRepoRoot;
      const wrapperPosixChdirs = parsedWrapper.posixChdirs;
      const wrapperPosixChdirsBase = parsedWrapper.posixChdirsBase;
      const wrapperScriptPath = parsedWrapper.wrapperScriptPath;
      addWrapperInteropRoot({
        windowsPath: scriptRoot.windowsPath,
        path: scriptRoot.path,
        ...(parsedWrapper.barePathLookup ? { barePathLookup: true } : {}),
        ...(wrapperPosixChdirsBase ? { posixChdirsBase: wrapperPosixChdirsBase } : {}),
        ...(wrapperPosixChdirs ? { posixChdirs: wrapperPosixChdirs } : {}),
        ...(wrapperScriptPath ? { wrapperScriptPath } : {}),
        ...(hasEnvOverrides(parsedWrapper.envOverrides) ? { envOverrides: parsedWrapper.envOverrides } : {}),
      });
      const cargoArgs = parsedWrapper.cargoArgs;
      if (!hasCargoTestNoRunFlag(cargoArgs) && !hasCargoTestHelpFlag(cargoArgs)) {
        const win32WrapperMsys = platform === "win32";
        const { steps } = collectCargoTargetSteps([], cargoArgs, { includeRawArg: win32WrapperMsys });
        const manifestStep = steps.find((step) => step.kind === "manifest");
        const inlineMsysExcl = win32WrapperMsys && manifestStep
          ? envOverrideInfo(parsedWrapper.envOverrides, "MSYS2_ARG_CONV_EXCL", "win32")
          : { defined: false, value: undefined };
        const effectiveManifestStep = win32WrapperMsys && manifestStep
          ? convertMsysCargoSteps([manifestStep], "win32", inlineMsysExcl.value)[0]
          : manifestStep;
        const unresolvedMsysCargoPath = win32WrapperMsys && manifestStep
          ? findUnresolvedMsysCargoPath([manifestStep], "win32", inlineMsysExcl.value)
          : undefined;
        const bareHasKnownAbsoluteTarget = Boolean(
          parsedWrapper.barePathLookup &&
          effectiveManifestStep?.value &&
          isWindowsAbsolutePath(effectiveManifestStep.value, { allowForwardUnc: true }),
        );
        const hasEnvChdirState = Boolean(
          parsedWrapper.unresolvedEnvChdir ||
          parsedWrapper.unresolvedEnvDriveRelative ||
          (parsedWrapper.envChdirDirs && parsedWrapper.envChdirDirs.length > 0) ||
          (wrapperPosixChdirs && wrapperPosixChdirs.length > 0),
        );
        const needsOuterMsysExclCheck = win32WrapperMsys &&
          Boolean(manifestStep) &&
          !inlineMsysExcl.defined &&
          !parsedWrapper.unresolvedEnvChdir &&
          !parsedWrapper.unresolvedEnvDriveRelative &&
          (
            msysDrivePathToWindows(manifestStep.value, "win32") !== undefined ||
            isUnmappedMsysPosixPath(manifestStep.value, "win32")
          );
        if (!parsedWrapper.barePathLookup || bareHasKnownAbsoluteTarget || Boolean(unresolvedMsysCargoPath)) {
          const target = buildWrapperManifestTarget(scriptRoot, effectiveManifestStep?.value, platform, {
            posixChdirs: wrapperPosixChdirs,
            posixChdirsBase: wrapperPosixChdirsBase,
            wrapperScriptPath,
            findManifestUpward: !parsedWrapper.barePathLookup,
          });
          addRoot({
            ...target,
            stageKind: "wrapper",
            interopRoot: scriptRoot.path,
            ...(scriptRoot.windowsPath ? { interopRootWindows: true } : {}),
            ...(parsedWrapper.barePathLookup ? { barePathLookup: true } : {}),
            ...(parsedWrapper.fromEnvChdir && !manifestStep ? { fromEnvChdir: true } : {}),
            ...(parsedWrapper.envChdirDirs ? { envChdirDirs: parsedWrapper.envChdirDirs } : {}),
            ...(parsedWrapper.unresolvedEnvChdir ? { unresolvedEnvChdir: parsedWrapper.unresolvedEnvChdir } : {}),
            ...(parsedWrapper.unresolvedEnvDriveRelative
              ? {
                unresolvedEnvDriveRelative: parsedWrapper.unresolvedEnvDriveRelative,
                unresolvedDriveRelative: parsedWrapper.unresolvedEnvDriveRelative,
              }
              : {}),
            ...(unresolvedMsysCargoPath ? { unresolvedMsysCargoPath } : {}),
            ...(hasEnvOverrides(parsedWrapper.envOverrides) ? { envOverrides: parsedWrapper.envOverrides } : {}),
            ...(needsOuterMsysExclCheck
              ? {
                ...(parsedWrapper.barePathLookup ? {} : { msysBaseCwd: scriptRoot.path }),
                msysCargoSteps: [manifestStep],
              }
              : {}),
          });
        } else if (hasEnvChdirState) {
          addRoot({
            windowsPath: scriptRoot.windowsPath,
            path: scriptRoot.path,
            findManifestUpward: false,
            stageKind: "wrapper",
            barePathLookup: true,
            skipRepositoryBudgetCheck: true,
            interopRoot: scriptRoot.path,
            ...(scriptRoot.windowsPath ? { interopRootWindows: true } : {}),
            ...(wrapperPosixChdirsBase ? { posixChdirsBase: wrapperPosixChdirsBase } : {}),
            ...(wrapperPosixChdirs ? { posixChdirs: wrapperPosixChdirs } : {}),
            ...(parsedWrapper.envChdirDirs ? { envChdirDirs: parsedWrapper.envChdirDirs } : {}),
            ...(parsedWrapper.unresolvedEnvChdir ? { unresolvedEnvChdir: parsedWrapper.unresolvedEnvChdir } : {}),
            ...(parsedWrapper.unresolvedEnvDriveRelative
              ? {
                unresolvedEnvDriveRelative: parsedWrapper.unresolvedEnvDriveRelative,
                unresolvedDriveRelative: parsedWrapper.unresolvedEnvDriveRelative,
              }
              : {}),
            ...(hasEnvOverrides(parsedWrapper.envOverrides) ? { envOverrides: parsedWrapper.envOverrides } : {}),
          });
        }
      }
      continue;
    }
    if (parsedWrapper?.syntaxOnly && !namedWrapperStage) {
      continue;
    }
    const envUnwrapped = parsedWrapper?.directCargo ? undefined : unwrapSimpleEnvPrefix(command, args, platform);
    const recognizedDirectCargo = recognizeDirectCargoStage(command, args, {
      stageBaseCwd: stageBase.path,
      stageBaseIsWindows: stageBase.windowsPath,
      platform,
      parsedWrapper,
      envUnwrapped,
    });
    if (recognizedDirectCargo) {
      const { command: cargoCommand, parsedCargo, fromShell } = recognizedDirectCargo;
      const directEnvOverrides = recognizedDirectCargo.envOverrides;
      const isWin32Cargo = /\.exe$/iu.test(cargoCommand);
      if (hasCargoTestNoRunFlag(parsedCargo.cargoTestArgs)) {
        if (namedWrapperStage) {
          mode = "wrapper";
        }
        continue;
      }
      const hasCargoHelp = Boolean(parsedCargo.hasGlobalHelp) || hasCargoTestHelpFlag(parsedCargo.cargoTestArgs);
      if (isWin32Cargo || (platform === "win32" && hasCargoHelp)) hasDirectWin32 = true;
      if (platform === "win32") {
        addDirectTempStage({
          isWin32Cargo,
          ...(hasEnvOverrides(directEnvOverrides) ? { envOverrides: directEnvOverrides } : {}),
        });
      }
      if (namedWrapperStage) {
        mode = "wrapper";
      } else if (mode !== "wrapper") {
        if (isWin32Cargo) mode = "direct-win32";
        else if (!mode) mode = "direct";
      }
      if (hasCargoHelp) {
        continue;
      }
      let afterEnvCwd;
      let posixChdirs;
      let win32EnvChdir;
      if (fromShell) {
        const shellPosixChdirs = recognizedDirectCargo.posixChdirs ?? [];
        const deferPosixChdirs = platform !== "win32" && isWin32Cargo && !stageBase.windowsPath && shellPosixChdirs.length > 0;
        if (deferPosixChdirs) {
          afterEnvCwd = { cwd: recognizedDirectCargo.cwd, isWindows: recognizedDirectCargo.cwdIsWindows };
          posixChdirs = [...shellPosixChdirs];
        } else if (shellPosixChdirs.length > 0) {
          afterEnvCwd = applyChdirs(recognizedDirectCargo.cwd, recognizedDirectCargo.cwdIsWindows, shellPosixChdirs, {
            msysShell: false,
            platform,
          });
        } else {
          afterEnvCwd = {
            cwd: recognizedDirectCargo.cwd,
            isWindows: recognizedDirectCargo.cwdIsWindows,
            ...(recognizedDirectCargo.envChdirDirs ? { resolvedSteps: recognizedDirectCargo.envChdirDirs } : {}),
            ...(recognizedDirectCargo.unresolvedEnvChdir ? { unresolvedEnvChdir: recognizedDirectCargo.unresolvedEnvChdir } : {}),
            ...(recognizedDirectCargo.unresolvedEnvDriveRelative ? { unresolvedDriveRelative: recognizedDirectCargo.unresolvedEnvDriveRelative } : {}),
          };
        }
        win32EnvChdir = platform === "win32" && Boolean(recognizedDirectCargo.envChdirDirs?.length);
      } else {
        const deferPosixChdirs = platform !== "win32" && isWin32Cargo && !stageBase.windowsPath &&
          Boolean(envUnwrapped && envUnwrapped.chdirs.length > 0);
        const hasEnvChdirs = Boolean(envUnwrapped && envUnwrapped.chdirs.length > 0);
        afterEnvCwd = deferPosixChdirs
          ? { cwd: stageBase.path, isWindows: false }
          : (hasEnvChdirs
            ? applyChdirs(stageBase.path, stageBase.windowsPath, envUnwrapped.chdirs, {
              // On Win32, `env`/`env.exe` is MSYS `env` and accepts `/x/...`
              // drive paths; keep this scoped solely to recognized `env -C`.
              msysShell: platform === "win32",
              platform,
            })
            : { cwd: stageBase.path, isWindows: stageBase.windowsPath });
        posixChdirs = deferPosixChdirs ? [...envUnwrapped.chdirs] : undefined;
        win32EnvChdir = platform === "win32" && hasEnvChdirs;
      }
      const msysEnvDirectCargo = platform === "win32" && (Boolean(envUnwrapped?.unwrappedEnv) || Boolean(fromShell));
      const { steps, hasExplicitManifest } = collectCargoTargetSteps(
        parsedCargo.preSubcommandArgs,
        parsedCargo.cargoTestArgs,
        { includeRawArg: msysEnvDirectCargo, globalChdirs: parsedCargo.globalChdirs },
      );
      const inlineMsysExcl = msysEnvDirectCargo
        ? envOverrideInfo(directEnvOverrides, "MSYS2_ARG_CONV_EXCL", "win32")
        : { defined: false, value: undefined };
      const effectiveSteps = msysEnvDirectCargo && steps.length > 0
        ? convertMsysCargoSteps(steps, "win32", inlineMsysExcl.value)
        : steps;
      const unresolvedMsysCargoPath = msysEnvDirectCargo && steps.length > 0
        ? findUnresolvedMsysCargoPath(steps, "win32", inlineMsysExcl.value)
        : undefined;
      const needsOuterMsysExclCheck = msysEnvDirectCargo &&
        !inlineMsysExcl.defined &&
        !afterEnvCwd.unresolvedEnvChdir &&
        !afterEnvCwd.unresolvedDriveRelative &&
        steps.some((step) => (
          msysDrivePathToWindows(step.value, "win32") !== undefined ||
          isUnmappedMsysPosixPath(step.value, "win32")
        ));
      const builtTarget = buildDirectCargoTarget(
        afterEnvCwd.cwd,
        afterEnvCwd.isWindows,
        effectiveSteps,
        hasExplicitManifest,
        {
          isWin32Cargo,
          platform,
          posixChdirs,
          fromEnvChdir: win32EnvChdir && steps.length === 0,
          envChdirDirs: win32EnvChdir ? afterEnvCwd.resolvedSteps : undefined,
          unresolvedEnvChdir: afterEnvCwd.unresolvedEnvChdir,
          unresolvedEnvDriveRelative: afterEnvCwd.unresolvedDriveRelative,
          unresolvedMsysCargoPath,
          envOverrides: directEnvOverrides,
        },
      );
      addRoot({
        ...builtTarget,
        ...(needsOuterMsysExclCheck ? { msysBaseCwd: afterEnvCwd.cwd, msysCargoSteps: steps } : {}),
      });
      continue;
    }
    if (namedWrapperStage) {
      mode = "wrapper";
      const scriptRoot = { windowsPath: stageBase.windowsPath, path: stageBase.path };
      addWrapperInteropRoot({
        windowsPath: scriptRoot.windowsPath,
        path: scriptRoot.path,
      });
      const target = buildWrapperManifestTarget(scriptRoot, undefined, platform);
      addRoot({
        ...target,
        stageKind: "wrapper",
        interopRoot: scriptRoot.path,
        ...(scriptRoot.windowsPath ? { interopRootWindows: true } : {}),
      });
      continue;
    }
    // Preserve the base wrapper temp-directory fallback for unrecognized argv
    // forms naming `test-rust.sh` (such as `nice`, `timeout`, or `bash -O`),
    // excluding opaque `-c` script bodies so comments/data/compound `-c` text
    // fragments are never misclassified; `scripts/test-temp-root.mjs` validates
    // the actual expanded checkout and wrapper temp before Cargo starts.
    const fallbackCommand = envUnwrapped ? envUnwrapped.command : command;
    const fallbackArgs = envUnwrapped ? envUnwrapped.args : args;
    const shellScriptArg = isPosixShellProgram(fallbackCommand)
      ? findPosixShellScriptArg(fallbackArgs, {
        allowBashLongOptions: supportsBashExecOptions(fallbackCommand, platform),
      })
      : undefined;
    if (fallbackHasTestRustScriptArg(fallbackCommand, fallbackArgs, shellScriptArg)) {
      mode = "wrapper";
      addWrapperInteropRoot({
        windowsPath: rootIsWindows,
        path: request.root,
        barePathLookup: true,
        ...(platform !== "win32" && !rootIsWindows && envUnwrapped?.chdirs.length > 0
          ? { posixChdirs: [...envUnwrapped.chdirs] }
          : {}),
        ...(hasEnvOverrides(envUnwrapped?.envOverrides) ? { envOverrides: envUnwrapped.envOverrides } : {}),
      });
    }
  }
  return {
    mode,
    repositoryRoots,
    ...(hasDirectWin32 ? { hasDirectWin32: true } : {}),
    ...(wrapperInteropRoots.length > 0 ? { wrapperInteropRoots } : {}),
    ...(directTempStages.length > 0 ? { directTempStages } : {}),
  };
}
