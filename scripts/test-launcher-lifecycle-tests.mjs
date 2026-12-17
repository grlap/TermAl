// Real process witnesses for launcher ownership; no product tests are run here.
import assert from "node:assert/strict";
import { execFile, execFileSync, spawn, spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { copyFileSync, existsSync, mkdirSync, readFileSync, readdirSync, rmdirSync, symlinkSync, writeFileSync, unlinkSync } from "node:fs";
import { createServer } from "node:http";
import { basename, dirname, join, resolve } from "node:path";
import test, { describe } from "node:test";
import { promisify } from "node:util";
import { EventEmitter } from "node:events";
import { PassThrough } from "node:stream";
import { fileURLToPath, pathToFileURL } from "node:url";
import { gzipSync } from "node:zlib";
import { createRun, executeRun, notifyStall, recoverRun, requiredStages, startDetachedRun, summarize, saveProgressObservation } from "./test-launcher.mjs";
import { runOwnedCommand } from "./test-process-owner.mjs";
import { startPosixOwner } from "./test-process-owner-posix.mjs";
import { watchCommandProgress } from "./test-command-progress.mjs";
import { registrationHost } from "./test-launcher-registration-fixtures.mjs";
import { cancelKeyEnvironment, requestRunCancellation } from "./test-run-cancellation.mjs";
import { writeUiBootstrapFixture } from "./test-ui-bootstrap-fixtures.mjs";

const gone = (pid) => {
  try { process.kill(pid, 0); return false; }
  catch (error) { return error.code === "ESRCH"; }
};
// Inspect a live PID's command line to distinguish our witness from a recycled
// PID. Fast-path ESRCH; treat POSIX zombies as still unreaped ("alive"),
// require positive replacement evidence (a readable non-empty command line
// lacking our marker) or a follow-up ESRCH before reporting "gone", and fail
// closed ("unknown") on unreadable or erroring probes.
const processCommandLine = (pid) => {
  if (!Number.isSafeInteger(pid) || pid <= 0) return { kind: "error" };
  if (process.platform === "win32") {
    const query = spawnSync("powershell.exe", [
      "-NoProfile", "-NonInteractive", "-Command",
      `$ProgressPreference = 'SilentlyContinue'; $ErrorActionPreference = 'Stop'; $p = Get-CimInstance Win32_Process -Filter "ProcessId = ${pid}" -ErrorAction Stop; if ($null -eq $p) { [Console]::Out.Write('EXITED') } elseif ($null -eq $p.CommandLine -or $p.CommandLine.Length -eq 0) { [Console]::Out.Write('UNREADABLE') } else { [Console]::Out.Write('CMD:' + $p.CommandLine) }`,
    ], { encoding: "utf8", windowsHide: true });
    if (query.error || query.status !== 0 || query.stderr.trim() !== "") return { kind: "error" };
    if (query.stdout === "EXITED") return { kind: "exited" };
    if (query.stdout === "UNREADABLE") return { kind: "unreadable" };
    if (query.stdout.startsWith("CMD:")) return { kind: "command", value: query.stdout.slice(4) };
    return { kind: "error" };
  }
  const query = spawnSync("ps", ["-ww", "-o", "stat=,args=", "-p", String(pid)], { encoding: "utf8" });
  if (query.error || query.stderr.trim() !== "") return { kind: "error" };
  if (query.status !== 0) return { kind: "exited" };
  const match = query.stdout.trim().match(/^(\S+)(?:\s+(.*))?$/su);
  if (!match) return { kind: "unreadable" };
  const [, stat, args = ""] = match;
  if (stat.startsWith("Z")) return { kind: "zombie" };
  if (args.length === 0 || (args.startsWith("[") && args.endsWith("]"))) return { kind: "unreadable" };
  return { kind: "command", value: args };
};
const witnessState = (pid, marker, { probeCommandLine = processCommandLine, isGone = gone } = {}) => {
  if (isGone(pid)) return "gone";
  const observed = probeCommandLine(pid);
  if (observed.kind === "zombie") return "alive";
  if (observed.kind === "command") {
    return observed.value.includes(marker) ? "alive" : "gone";
  }
  if (observed.kind === "exited") {
    return isGone(pid) ? "gone" : "unknown";
  }
  return "unknown";
};
const tick = () => new Promise((resolve) => setTimeout(resolve, 10));
async function waitForFile(path, signal) {
  while (!existsSync(path)) {
    signal.throwIfAborted();
    await tick();
  }
  return readFileSync(path, "utf8");
}

// The only safety owner is the outer test process, never the launcher or the
// command. Otherwise the fixture could clean up the very leak it must expose.
// Readiness and release files are barriers; elapsed time decides no assertion.
function processTree(t, root, env) {
  const path = (name) => join(root, ".git", `lifecycle-${name}`);
  const witnessToken = `termal-lifecycle-witness-${randomBytes(12).toString("hex")}`;
  const markerFor = (name) => `${witnessToken}-${name}`;
  const leaf = path("leaf.cjs");
  writeFileSync(leaf, [
    "const fs = require('node:fs');",
    "const [ready, release, owner] = process.argv.slice(2);",
    "const ownerAlive = () => { try { process.kill(Number(owner), 0); return true; } catch (e) { return e.code !== 'ESRCH'; } };",
    "fs.writeFileSync(ready + '.partial', JSON.stringify({ pid: process.pid, parent: process.ppid }));",
    "fs.renameSync(ready + '.partial', ready);",
    "setInterval(() => { if (fs.existsSync(release) || !ownerAlive()) process.exit(0); }, 10);",
  ].join("\n"));
  const command = path("command.cjs");
  const commandArgs = [command, markerFor("command")];
  writeFileSync(command, [
    "const fs = require('node:fs');",
    "const { spawn } = require('node:child_process');",
    `const owner = ${process.pid};`,
    "const ownerAlive = () => { try { process.kill(owner, 0); return true; } catch (e) { return e.code !== 'ESRCH'; } };",
    // Match windows-containment.cjs's independent-leaf witness. libuv's
    // private Windows job kills ordinary Node children when this Node parent
    // exits. Skipping that extra job models a native Cargo/test descendant;
    // it does not request breakaway from a strict enclosing launcher job.
    `spawn(process.execPath, [${JSON.stringify(leaf)}, ${JSON.stringify(path("grandchild.pid"))}, ${JSON.stringify(path("release-grandchild"))}, String(owner), ${JSON.stringify(markerFor("grandchild"))}], { stdio: 'ignore', windowsHide: true, detached: process.platform === 'win32' });`,
    "fs.writeSync(1, 'running 1 test\\n');",
    `fs.writeFileSync(${JSON.stringify(path("command.pid") + ".partial")}, JSON.stringify({ pid: process.pid, parent: process.ppid }));`,
    `fs.renameSync(${JSON.stringify(path("command.pid") + ".partial")}, ${JSON.stringify(path("command.pid"))});`,
    "let progressed = false;",
    "setInterval(() => {",
    `  if (fs.existsSync(${JSON.stringify(path("release-command"))}) || !ownerAlive()) process.exit(0);`,
    `  if (!progressed && fs.existsSync(${JSON.stringify(path("request-progress"))})) {`,
    "    progressed = true; fs.writeSync(1, 'test fixture is making progress\\n');",
    `    fs.writeFileSync(${JSON.stringify(path("progress-written"))}, 'written');`,
    "  }",
    "}, 10);",
  ].join("\n"));
  const sibling = spawn(process.execPath, [
    leaf, path("sibling.pid"), path("release-sibling"), String(process.pid), markerFor("sibling"),
  ], { cwd: dirname(root), env, windowsHide: true, stdio: "ignore" });
  const siblingClosed = new Promise((resolve) => sibling.once("close", resolve));
  const state = (name, pid) => {
    if (name === "sibling") {
      return sibling.exitCode !== null || sibling.signalCode !== null || gone(pid) ? "gone" : "alive";
    }
    return witnessState(pid, markerFor(name));
  };
  const release = (name) => writeFileSync(path(`release-${name}`), "release");
  const releaseAll = () => {
    for (const name of ["command", "grandchild", "sibling"]) release(name);
  };
  // A runner timeout may cancel the test while it is waiting for a barrier.
  // Release only this fixture's processes; never enumerate or kill by name.
  t.signal.addEventListener("abort", releaseAll, { once: true });
  let cleanupPromise;
  const cleanup = () => cleanupPromise ??= (async () => {
    releaseAll();
    await siblingClosed;
    for (const name of ["command", "grandchild"]) {
      if (!existsSync(path(`${name}.pid`))) continue;
      const { pid } = JSON.parse(readFileSync(path(`${name}.pid`), "utf8"));
      while (true) {
        const current = state(name, pid);
        assert.notEqual(current, "unknown", `unable to verify cleanup of ${name} pid ${pid}`);
        if (current === "gone") break;
        await tick();
      }
    }
    t.signal.removeEventListener("abort", releaseAll);
  })();
  t.after(cleanup);
  return {
    command,
    commandArgs,
    state,
    release,
    cleanup,
    path,
    async ready(completion) {
      const read = async () => {
        const pids = {};
        const identities = {};
        for (const name of ["command", "grandchild", "sibling"]) {
          identities[name] = JSON.parse(await waitForFile(path(`${name}.pid`), t.signal));
          pids[name] = identities[name].pid;
          assert.equal(gone(pids[name]), false, `${name} must actually be alive`);
        }
        assert.equal(identities.grandchild.parent, pids.command,
          "the witness must be a real descendant, not another direct child of the test");
        assert.equal(identities.sibling.parent, process.pid);
        return pids;
      };
      return completion ? Promise.race([read(), completion.then((result) => {
        throw new Error(`fixture command ended before readiness: ${JSON.stringify(result)}`);
      })]) : read();
    },
  };
}

export function registerLauncherLifecycleTests({ repository, stage, json, isolatedDetachedRepository, copiedLauncherFiles }) {
  // Keep agent-created fixture files inside this checkout under Greg's rule,
  // even when an outer runner selected a user/system temporary managed root.
  // The repository helper removes passing fixtures and preserves failed ones
  // here for the holder's explicit PID audit and failure investigation.
  const fixtureDirectory = resolve(dirname(fileURLToPath(import.meta.url)), "..", ".tmp", "launcher-lifecycle");
  const lifecycleRepository = (t, callback) => {
    mkdirSync(fixtureDirectory, { recursive: true });
    return repository(t, callback, undefined, fixtureDirectory);
  };

  describe("lifecycle-early", { concurrency: 4 }, () => {
  test("witness liveness distinguishes our marker, PID reuse, zombies, and fail-closed unreadable probes", async () => {
    const marker = `termal-witness-live-${randomBytes(12).toString("hex")}`;
    const otherMarker = `termal-witness-other-${randomBytes(12).toString("hex")}`;
    const child = spawn(process.execPath, [
      "-e", "process.on('disconnect', () => process.exit(0)); setInterval(() => {}, 1000);", marker,
    ], {
      windowsHide: true, stdio: ["ignore", "ignore", "ignore", "ipc"],
    });
    const closed = new Promise((resolveClose) => child.once("close", resolveClose));
    try {
      assert.equal(witnessState(child.pid, marker), "alive");
      assert.equal(witnessState(child.pid, otherMarker), "gone");
      assert.equal(witnessState(child.pid, marker, {
        probeCommandLine: () => ({ kind: "zombie" }),
        isGone: () => false,
      }), "alive");
      assert.equal(witnessState(child.pid, marker, {
        probeCommandLine: () => ({ kind: "unreadable" }),
        isGone: () => false,
      }), "unknown");
      assert.equal(witnessState(child.pid, marker, {
        probeCommandLine: () => ({ kind: "error" }),
        isGone: () => false,
      }), "unknown");
      assert.equal(witnessState(child.pid, marker, {
        probeCommandLine: () => ({ kind: "exited" }),
        isGone: () => false,
      }), "unknown");
    } finally {
      child.kill("SIGKILL");
      await closed;
    }
    assert.equal(witnessState(child.pid, marker), "gone");
  });

  test("detached focused CLI reports verification only after committed worker startup", async (t) => {
    await isolatedDetachedRepository(t, async (root, env) => {
      const scripts = join(root, "scripts");
      mkdirSync(scripts);
      for (const name of copiedLauncherFiles) copyFileSync(new URL(name, import.meta.url), join(scripts, name));
      const git = (args) => execFileSync("git", args, { cwd: root, env, windowsHide: true });
      git(["add", "--", "scripts", "mailbox"]);
      git(["commit", "--quiet", "--no-gpg-sign", "-m", "detached CLI fixture"]);
      const launch = (options, launchEnv = env) => promisify(execFile)(process.execPath, [
        join(scripts, "test-launcher.mjs"), "focused", "--detach", "--notify", "fixture-coordinator",
        ...options, "--", process.execPath, "-e", "0",
      ], { cwd: root, env: launchEnv, signal: t.signal, windowsHide: true });
      const banner = /^Detached focused launch\..*run summary.*$/mu;
      async function checkReady(options, committed) {
        const { stdout } = await launch(options);
        const started = /^STARTED (.+)$/mu.exec(stdout);
        assert.ok(started, "worker reached readiness");
        const directory = started[1].trimEnd();
        await waitForFile(join(directory, "notification.json"), t.signal);
        assert.equal(json(join(directory, "request.json")).input === "commit", committed);
        const notice = banner.exec(stdout);
        assert.equal(Boolean(notice), committed);
        if (notice) assert.ok(notice.index < started.index);
      }
      await checkReady([], true);
      await checkReady(["--input", "commit"], true);
      await checkReady(["--input", "plain"], false);
      writeFileSync(join(root, "tracked.txt"), "modified for automatic plain fallback");
      await checkReady([], false);
      await registrationHost(async (host) => {
        await assert.rejects(launch([], { ...env, TERMAL_BASE_URL: host.url }), (error) => {
          assert.equal(error.code, 1);
          assert.match(error.stderr, /HTTP 409/u);
          assert.doesNotMatch(error.stdout, banner);
          assert.doesNotMatch(error.stdout, /^STARTED /mu);
          return true;
        });
      }, { status: 409, autoAcknowledge: true, acceptRegistration: false, errorReason: "fixture registration refused" });
    });
  });

  if (process.platform === "win32") {
    test("focused lifecycle: owned Git Bash captures stdout and stderr", async (t) => {
      await lifecycleRepository(t, async (root, env) => {
        const { command } = requiredStages(process.platform, env).find((entry) => entry.name === "rust-tests");
        const log = join(root, ".git", "owned-bash.log");
        writeFileSync(join(root, ".git", "owned-stdio.sh"), [
          "#!/usr/bin/env sh",
          "printf 'stdout\\n'",
          "printf 'stderr\\n' >&2",
          "exec /usr/bin/printf 'child stdout\\n'",
          "",
        ].join("\n"), { mode: 0o755 });
        const outcome = await runOwnedCommand(command, ["-c", "exec .git/owned-stdio.sh"], {
          cwd: root, env, log, signal: t.signal,
        });
        assert.equal(outcome.code, 0, outcome.error);
        assert.equal(outcome.cleanup.state, "reaped");
        assert.equal(readFileSync(log, "utf8").replaceAll("\r\n", "\n"), "stdout\nstderr\nchild stdout\n");
      });
    });

    for (const redirected of [".tmp", "ow"]) {
      test(`focused lifecycle: redirected ${redirected} compiler scratch refuses without touching target`, async (t) => {
        await lifecycleRepository(t, async (root, env) => {
          const copyRoot = join(root, "helper-copy");
          const scripts = join(copyRoot, "scripts");
          mkdirSync(scripts, { recursive: true });
          for (const name of ["test-process-owner.mjs", "test-process-owner-windows.mjs"]) {
            copyFileSync(fileURLToPath(new URL(name, import.meta.url)), join(scripts, name));
          }
          // Target is outside the copied helper checkout but still inside this
          // disposable repository. Neither compiler nor cleanup may touch it.
          const target = join(root, "untouched-compiler-target");
          mkdirSync(target);
          const marker = join(target, "keep.txt");
          writeFileSync(marker, "untouched");
          const temporary = join(copyRoot, ".tmp");
          if (redirected === "ow") mkdirSync(temporary);
          const link = redirected === ".tmp" ? temporary : join(temporary, "ow");
          symlinkSync(target, link, "junction");
          try {
            const { runOwnedCommand: runCopied } = await import(pathToFileURL(join(scripts, "test-process-owner.mjs")));
            const commandMarker = join(root, ".git", "redirected-command-must-not-run");
            const outcome = await runCopied(process.execPath, ["-e", `require('node:fs').writeFileSync(${JSON.stringify(commandMarker)}, 'ran')`], {
              cwd: root, env, log: join(root, ".git", "redirected-compiler.log"),
            });
            assert.equal(outcome.code, 1);
            assert.match(outcome.error, /compiler scratch refuses redirected directory/u);
            assert.equal(outcome.bootstrapPid, undefined, "PowerShell must not start");
            assert.equal(existsSync(commandMarker), false);
            assert.deepEqual(readdirSync(target), ["keep.txt"], "no scratch or child directories may be created through the junction");
            assert.equal(readFileSync(marker, "utf8"), "untouched");
          } finally {
            // Remove the fixture junction itself before repository cleanup.
            unlinkSync(link);
          }
        });
      });
    }
  }
  test("focused lifecycle: owner exit and stderr survive a missing result ledger", async (t) => {
    await lifecycleRepository(t, async (root, env) => {
      const outcome = await runOwnedCommand(process.execPath, [], {
        cwd: root, env, log: join(root, ".git", "bootstrap.log"),
      }, { spawnOwner: () => {
        const owner = new EventEmitter();
        owner.stdin = new PassThrough(); owner.stdout = new PassThrough(); owner.stderr = new PassThrough();
        queueMicrotask(() => {
          // ChildProcess close is after stdio delivery. Model that ordering
          // explicitly instead of relying on PassThrough nextTick scheduling.
          owner.stderr.emit("data", "fixture bootstrap refused\n");
          owner.emit("close", 71, null);
        });
        return owner;
      } });
      assert.equal(outcome.code, 1);
      assert.equal(outcome.cleanup.state, "unresolved");
      assert.deepEqual(outcome.ownerDiagnostics, { code: 71, signal: null, stderr: "fixture bootstrap refused\n" });
      assert.match(outcome.error, /exit=71.*fixture bootstrap refused/u);
      assert.doesNotMatch(outcome.error, /ENOENT/u);
      const runDir = await createRun({ root, stages: [stage("focused")] }, env);
      const entry = { name: "focused", state: "failed", ...outcome,
        ownerDiagnostics: { ...outcome.ownerDiagnostics, stderr: outcome.ownerDiagnostics.stderr + "x".repeat(5000) } };
      writeFileSync(join(runDir, "results.json"), JSON.stringify({ ...json(join(runDir, "results.json")),
        state: "failed", exitCode: 1, ended: new Date().toISOString(), stages: [entry] }));
      const summary = await summarize(runDir);
      assert.match(summary, /owner exit=71 signal=none stderr=fixture bootstrap refused/u);
      assert.ok(summary.split("\n").find((line) => line.startsWith("owner exit=")).length <= 2400);
      assert.doesNotMatch(summary, /x{5000}/u);
    });
  });

  test("focused lifecycle: Windows records its native owner before command admission", async (t) => {
    await lifecycleRepository(t, async (root) => {
      const events = [];
      const outcome = await runOwnedCommand("fixture", [], {
        cwd: root, env: { WITNESS: "fixture" }, log: join(root, ".git", "native-identity.log"),
        onOwner: ({ pid, bootstrapPid }) => events.push(["owner", pid, bootstrapPid]),
      }, { platform: "win32", spawnOwner: (_program, args) => {
        const { nonce, ledger } = json(args.at(-1));
        const owner = new EventEmitter();
        owner.pid = 2;
        owner.stdin = new PassThrough();
        owner.stdout = new PassThrough();
        owner.stderr = new PassThrough();
        owner.stdin.on("data", (bytes) => events.push(["environment", JSON.parse(bytes).WITNESS]));
        const send = (message) => owner.stdout.write(`TERMAL_OWNER ${JSON.stringify({ nonce, ...message })}\n`);
        queueMicrotask(() => {
          send({ type: "bootstrap", pid: 3 });
          const result = { nonce, code: 0, pid: 4, interrupted: false,
            cleanup: { state: "reaped", trigger: "command-exit", pids: [] } };
          writeFileSync(ledger, JSON.stringify(result));
          send({ type: "finished", result });
          owner.emit("close", 0, null);
        });
        return owner;
      } });
      assert.deepEqual(events, [["owner", 2, undefined], ["owner", 2, 3], ["environment", "fixture"]]);
      assert.equal(outcome.code, 0, outcome.error);
      assert.equal(outcome.bootstrapPid, 3);
    });
  });

  for (const phase of ["before admission", "before ledger", "after ledger"]) {
    test(`focused lifecycle: Windows guardian loss ${phase}`, async (t) => {
      await lifecycleRepository(t, async (root, env) => {
        const runDir = await createRun({ root, stages: [stage("focused")] }, env);
        const resultPath = join(runDir, "results.json");
        const cleanup = { state: "reaped", trigger: phase === "after ledger" ? "command-exit" : "launcher-exit",
          pids: [], ownership: "windows-job" };
        const controller = new AbortController();
        let nativeEnvironmentReceived = false;
        let ownerRequest;
        const run = executeRun(runDir, env, {
          cancellationController: controller, cancellationKey: randomBytes(32).toString("hex"),
          ownedCommand: (command, args, options) => runOwnedCommand(command, args, options, {
            platform: "win32",
            spawnOwner: (_program, ownerArgs) => {
              ownerRequest = json(ownerArgs.at(-1));
              const owner = new EventEmitter();
              owner.pid = 4243;
              owner.stdin = new PassThrough();
              owner.stdout = new PassThrough();
              owner.stderr = new PassThrough();
              owner.stdin.on("data", () => { nativeEnvironmentReceived = true; });
              queueMicrotask(() => {
                const { nonce, ledger } = ownerRequest;
                if (phase !== "before admission") {
                  owner.stdout.write(`TERMAL_OWNER ${JSON.stringify({ type: "bootstrap", nonce, pid: 4244 })}\n`);
                }
                if (phase === "after ledger") {
                  writeFileSync(ledger, JSON.stringify({ nonce, code: 7, interrupted: false, cleanup }));
                  controller.abort("crossed stop after ledger");
                }
                owner.emit("close", 1, null);
              });
              return owner;
            },
          }),
        });
        if (phase !== "before ledger") {
          const result = await run;
          assert.equal(result.state, "failed");
          assert.equal(result.exitCode, phase === "after ledger" ? 7 : 1);
          assert.match(result.stages[0].error, /process owner failed/u);
          assert.ok(result.ended);
          assert.equal(nativeEnvironmentReceived, phase === "after ledger");
          assert.equal(existsSync(ownerRequest.ledger), phase === "after ledger");
          if (phase === "after ledger") {
            assert.equal(result.interrupted, undefined);
            assert.deepEqual(result.stages[0].cleanup, cleanup);
          }
          return;
        }
        await assert.rejects(run, /native process owner pid 4244 has no confirmed cleanup ledger/u);
        assert.equal(nativeEnvironmentReceived, true);
        const bytes = readFileSync(resultPath, "utf8");
        const running = JSON.parse(bytes);
        assert.equal(running.ended, undefined);
        assert.equal(running.stages[0].state, "running");
        assert.equal(running.stages[0].processOwner.bootstrapPid, 4244);
        await assert.rejects(recoverRun(runDir, env, { isAlive: (pid) => pid === 4244 }),
          /process owner pid 4244 may still be cleaning up/u);
        assert.equal(readFileSync(resultPath, "utf8"), bytes);
        writeFileSync(ownerRequest.ledger, JSON.stringify({ nonce: ownerRequest.nonce, cleanup }));
        assert.equal((await recoverRun(runDir, env, { isAlive: () => false })).settled, true);
        const recovered = json(resultPath);
        assert.equal(recovered.state, "failed");
        assert.equal(recovered.stages[0].interrupted, true);
        assert.deepEqual(recovered.stages[0].cleanup, cleanup);
      });
    });
  }

  test("focused lifecycle: an early POSIX interrupt is repeated after the owner attaches its listener", async (t) => {
    await lifecycleRepository(t, async (root, env) => {
      const controller = new AbortController();
      let owner, request, sent = 0, started;
      const acknowledged = new Promise((done) => { started = done; });
      const running = runOwnedCommand("fixture", [], {
        cwd: root, env: { ...env, NODE_COMPILE_CACHE: "/tmp/termal-fixture-cache" },
        log: join(root, ".git", "early-interrupt.log"), signal: controller.signal,
        onOwner: () => controller.abort("before ESM listener"),
      }, { platform: "linux", spawnOwner: (_program, args) => {
        request = json(args.at(-1));
        owner = new EventEmitter(); owner.pid = 2; owner.connected = true;
        owner.stderr = new PassThrough();
        // The first send is deliberately lost before the simulated listener.
        owner.send = (_message, callback) => { sent += 1; callback(); };
        queueMicrotask(() => { owner.emit("message", { type: "started", nonce: request.nonce, pid: 3 }); started(); });
        return owner;
      } });
      await acknowledged;
      try { assert.equal(sent, 2, "the acknowledgement must replay the previously lost interrupt"); }
      finally {
        const result = { nonce: request.nonce, code: sent === 2 ? 1 : 0, interrupted: sent === 2,
          cleanup: { state: sent === 2 ? "reaped" : "unresolved", trigger: "fixture", pids: [] } };
        writeFileSync(request.ledger, JSON.stringify(result));
        owner.emit("message", { type: "finished", nonce: request.nonce, result });
        owner.emit("close", 0, null);
        const outcome = await running;
        assert.equal(outcome.interrupted, true);
        assert.equal(outcome.cleanup.state, "reaped");
      }
    });
  });

  for (const exhausted of [false, true]) {
    test(`focused lifecycle: POSIX startup IPC loss ${exhausted ? "settles unresolved at the cleanup budget" : "reaps before readiness"}`, async () => {
      // Real production state machine; only the OS and transport are injected.
      // No Unix signal or pretend OS PID is sent on this Windows test host.
      const parent = new EventEmitter(); parent.connected = true; parent.env = {}; parent.pid = 1;
      parent.disconnect = () => { parent.connected = false; parent.emit("disconnect"); };
      parent.send = (message, callback) => callback(message.type === "started" ? new Error("EPIPE") : undefined);
      const child = new EventEmitter(); child.pid = 2;
      let unreferenced = false, alive = true, clock = 0;
      child.unref = () => { unreferenced = true; };
      const killed = [], order = [];
      const owner = startPosixOwner({ command: "fixture", args: [], cleanupBudgetMs: 5000, nonce: "fixture" }, {
        parent, spawnCommand: () => child, openLog: () => 7,
        closeLog: () => order.push("closed"),
        killGroup: (pid) => { killed.push(pid); if (!exhausted) alive = false; },
        groupAlive: () => alive, now: () => clock,
        sleep: async () => { clock += 1000; },
        persist: (result) => order.push(result),
      });
      child.emit("spawn");
      // The startup send callback must trigger cleanup before any readiness.
      await Promise.resolve(); await Promise.resolve();
      const result = await owner.finish("crossed-shutdown");
      assert.deepEqual(killed, [2]);
      assert.equal(result.code, 1);
      assert.equal(result.interrupted, true);
      assert.equal(result.cleanup.trigger, "launcher-exit");
      assert.equal(result.cleanup.state, exhausted ? "unresolved" : "reaped");
      assert.equal(unreferenced, true, "a root that never emits exit must not hold the guardian open");
      assert.equal(parent.connected, false);
      assert.equal(order[0], result, "durable failure precedes releasing the child reference");
      assert.equal(order[1], "closed");
      assert.equal(alive, exhausted);
      if (exhausted) assert.equal(clock, 5000);
    });
  }

  for (const code of [0, 7]) {
    test(`focused lifecycle: POSIX late stop during cleanup preserves observed exit ${code}`, async () => {
      const parent = new EventEmitter();
      parent.connected = true;
      parent.env = {};
      parent.disconnect = () => {
        parent.connected = false;
        parent.emit("disconnect");
      };
      const child = new EventEmitter();
      child.pid = 2;
      child.unref = () => {};
      const draining = Promise.withResolvers();
      const signaled = [];
      const ledgers = [];
      const sent = [];
      let groupAlive = true;
      parent.send = (message, callback) => {
        if (message.type === "finished") sent.push(message.result);
        callback();
      };
      const owner = startPosixOwner({ command: "fixture", args: [], cleanupBudgetMs: 5000, nonce: "fixture" }, {
        parent, spawnCommand: () => child, openLog: () => 7, closeLog: () => {},
        killGroup: (pid) => signaled.push(pid), groupAlive: () => groupAlive,
        now: () => 0, sleep: () => draining.promise, persist: (result) => ledgers.push(result),
      });
      child.emit("exit", code, null);
      assert.deepEqual(signaled, [2]);
      assert.equal(ledgers.length, 0, "cleanup must still be pending when the stop is delivered");
      parent.emit("message", { type: "interrupt", reason: "operator stopped during cleanup" });
      groupAlive = false;
      draining.resolve();
      const result = await owner.finish("fixture joined cleanup");
      assert.equal(result.code, code);
      assert.equal(result.interrupted, false);
      assert.equal(result.cleanup.trigger, "command-exit");
      assert.equal(result.cleanup.state, "reaped");
      assert.deepEqual(signaled, [2]);
      assert.deepEqual(ledgers, [result]);
      assert.deepEqual(sent, [result]);
    });
  }

  for (const outcome of ["settled", "permission-denied", "live", "unexpected-signal-error"]) {
    test(`focused lifecycle: POSIX permission result requires an absent-group probe (${outcome})`, async () => {
      const parent = new EventEmitter(); parent.connected = true; parent.env = {}; parent.pid = 1;
      parent.disconnect = () => { parent.connected = false; parent.emit("disconnect"); };
      parent.send = (_message, callback) => callback();
      const child = new EventEmitter(); child.pid = 2; child.unref = () => {};
      let signals = 0, probes = 0, clock = 0;
      const permission = () => Object.assign(new Error("kill EPERM"), { code: "EPERM" });
      const owner = startPosixOwner({ command: "fixture", args: [], cleanupBudgetMs: 5000, nonce: "fixture" }, {
        parent, spawnCommand: () => child, openLog: () => 7, closeLog: () => {}, persist: () => {},
        killGroup: () => {
          signals += 1;
          if (outcome === "unexpected-signal-error") throw Object.assign(new Error("signal EIO"), { code: "EIO" });
          throw permission();
        },
        groupAlive: () => {
          probes += 1;
          if (outcome === "settled" && probes > 1) return false; // ESRCH, only after reaping.
          if (outcome === "live") return true;
          throw permission();
        },
        now: () => clock, sleep: async () => { clock += 1000; },
      });
      child.emit("exit", 0, null);
      const result = await owner.finish("crossed-finish");
      assert.equal(signals, 1, "never signal a potentially reused group again");
      assert.equal(result.cleanup.state, outcome === "settled" ? "reaped" : "unresolved");
      assert.equal(result.code, outcome === "settled" ? 0 : 1);
      if (outcome === "settled") {
        assert.equal(probes, 2);
        assert.equal(clock, 1000);
        assert.equal(result.error, undefined);
      } else if (outcome === "unexpected-signal-error") {
        assert.equal(probes, 0);
        assert.match(result.error, /EIO/u);
      } else {
        assert.equal(clock, 5000, "keep the existing cleanup bound");
        assert.match(result.error, /signal=EPERM/u);
        assert.match(result.error, outcome === "live" ? /probe=present/u : /probe=EPERM/u);
      }
    });
  }

  test("focused lifecycle: POSIX owner receives separate POSIX env while delivering Windows-interop env over IPC", async (t) => {
    await lifecycleRepository(t, async (root) => {
      const stageEnv = {
        PATH: "/usr/bin:/bin",
        TEMP: "C:\\t\\termal\\tests\\run-1",
        NODE_COMPILE_CACHE: "C:\\t\\termal\\node-compile-cache",
        WSLENV: "FOO/p:TEMP:NODE_COMPILE_CACHE",
        TERMAL_SECRET_FIXTURE: "private-ipc-only",
      };
      const posixEnv = {
        PATH: "/usr/bin:/bin",
        TEMP: "/tmp/termal/tests/run-1",
        NODE_COMPILE_CACHE: "/tmp/termal/node-compile-cache",
      };
      for (const explicitOwnerEnv of [true, false]) {
        let spawnedOptions, requestText, request;
        const sentMessages = [];
        const running = runOwnedCommand("cargo.exe", ["test"], {
          cwd: root,
          env: stageEnv,
          ...(explicitOwnerEnv ? { ownerEnv: posixEnv } : {}),
          log: join(root, ".git", `posix-env-handoff-${explicitOwnerEnv ? "explicit" : "sanitized"}.log`),
        }, {
          platform: "linux",
          spawnOwner: (_program, args, options) => {
            spawnedOptions = options;
            requestText = readFileSync(args.at(-1), "utf8");
            request = JSON.parse(requestText);
            const owner = new EventEmitter();
            owner.pid = 4321;
            owner.connected = true;
            owner.stderr = new PassThrough();
            owner.send = (message, callback) => {
              sentMessages.push(message);
              callback?.();
              if (message.type === "env") {
                queueMicrotask(() => {
                  owner.emit("message", { type: "started", nonce: request.nonce, pid: 4322 });
                  const result = {
                    nonce: request.nonce, code: 0, signal: null, pid: 4322, interrupted: false,
                    cleanup: { state: "reaped", trigger: "command-exit", pids: [4322] },
                  };
                  writeFileSync(request.ledger, JSON.stringify(result));
                  owner.emit("message", { type: "finished", nonce: request.nonce, result });
                  owner.emit("close", 0, null);
                });
              }
            };
            queueMicrotask(() => {
              owner.emit("message", { type: "ready", nonce: request.nonce });
            });
            return owner;
          },
        });
        const outcome = await running;
        assert.equal(outcome.code, 0, outcome.error);
        assert.equal(request.awaitEnv, true);
        assert.equal(requestText.includes("TERMAL_SECRET_FIXTURE"), false, "stage env must never be persisted in owner request file");
        assert.equal(requestText.includes("C:\\\\t\\\\termal"), false, "Windows interop env must stay off disk");
        if (explicitOwnerEnv) {
          assert.deepEqual(spawnedOptions.env, posixEnv);
        } else {
          assert.equal(spawnedOptions.env.NODE_COMPILE_CACHE, undefined);
          assert.equal(spawnedOptions.env.PATH, stageEnv.PATH);
        }
        assert.equal(sentMessages.length, 1);
        assert.equal(sentMessages[0].type, "env");
        assert.equal(sentMessages[0].nonce, request.nonce);
        assert.deepEqual(sentMessages[0].env, stageEnv);
      }

      // An early abort before readiness must replay interrupt at `ready`
      // without delivering the stage environment or spawning the child.
      const controller = new AbortController();
      const abortSent = [];
      let abortRequest;
      const abortedRun = runOwnedCommand("cargo.exe", ["test"], {
        cwd: root,
        env: stageEnv,
        ownerEnv: posixEnv,
        log: join(root, ".git", "posix-env-handoff-early-abort.log"),
        signal: controller.signal,
        onOwner: () => controller.abort("stopped before ready"),
      }, {
        platform: "linux",
        spawnOwner: (_program, args) => {
          abortRequest = json(args.at(-1));
          const owner = new EventEmitter();
          owner.pid = 4323;
          owner.connected = true;
          owner.stderr = new PassThrough();
          owner.send = (message, callback) => {
            abortSent.push(message);
            callback?.();
            if (abortSent.length === 2 && message.type === "interrupt") {
              queueMicrotask(() => {
                const result = {
                  nonce: abortRequest.nonce, code: 1, signal: null, pid: null, interrupted: true,
                  cleanup: { state: "reaped", trigger: message.reason, pids: [] },
                };
                writeFileSync(abortRequest.ledger, JSON.stringify(result));
                owner.emit("message", { type: "finished", nonce: abortRequest.nonce, result });
                owner.emit("close", 0, null);
              });
            }
          };
          queueMicrotask(() => {
            owner.emit("message", { type: "ready", nonce: abortRequest.nonce });
          });
          return owner;
        },
      });
      const abortedOutcome = await abortedRun;
      assert.equal(abortedOutcome.interrupted, true);
      assert.equal(abortedOutcome.cleanup.state, "reaped");
      assert.deepEqual(abortSent.map((message) => message.type), ["interrupt", "interrupt"]);

      // If both `env` delivery and fallback `interrupt` writes fail with a
      // non-peer-closed error on a live channel (either via callback or
      // synchronously), the launcher must disconnect IPC so the owner settles
      // its durable reaped ledger, and surface the stop-write diagnostic.
      for (const interruptFailureMode of ["callback-error", "sync-throw"]) {
        let disconnected = false;
        const failedHandoff = await runOwnedCommand("cargo.exe", ["test"], {
          cwd: root,
          env: stageEnv,
          ownerEnv: posixEnv,
          log: join(root, ".git", `posix-env-handoff-disconnect-${interruptFailureMode}.log`),
        }, {
          platform: "linux",
          spawnOwner: (_program, args) => {
            const req = json(args.at(-1));
            const owner = new EventEmitter();
            owner.pid = 4324;
            owner.connected = true;
            owner.stderr = new PassThrough();
            owner.send = (message, callback) => {
              if (message.type === "interrupt") {
                const err = Object.assign(new Error(`EIO ${interruptFailureMode}`), { code: "EIO" });
                if (interruptFailureMode === "sync-throw") throw err;
                callback?.(err);
                return;
              }
              callback?.(Object.assign(new Error("EIO env"), { code: "EIO" }));
            };
            owner.disconnect = () => {
              disconnected = true;
              owner.connected = false;
              queueMicrotask(() => {
                const result = {
                  nonce: req.nonce, code: 1, signal: null, pid: null, interrupted: true,
                  cleanup: { state: "reaped", trigger: "launcher-exit", pids: [] },
                };
                writeFileSync(req.ledger, JSON.stringify(result));
                owner.emit("close", 0, null);
              });
            };
            queueMicrotask(() => {
              owner.emit("message", { type: "ready", nonce: req.nonce });
            });
            return owner;
          },
        });
        assert.equal(disconnected, true, `failed env and ${interruptFailureMode} stop writes must disconnect IPC`);
        assert.equal(failedHandoff.code, 1);
        assert.equal(failedHandoff.cleanup.state, "reaped");
        assert.match(failedHandoff.error, /owner environment delivery failed: EIO env; owner control failed: EIO /u);
      }

      // A crossed stop hitting peer-closed IPC errors (callback or sync throw)
      // must let buffered `finished` frames drain without calling local
      // disconnect (which in Node discards unread frames) and must preserve
      // the settled command outcome.
      for (const [label, settledCode, abortAfterFinished, errorCode, syncThrow] of [
        ["epipe-0", 0, false, "EPIPE", false],
        ["econnreset-7", 7, false, "ECONNRESET", false],
        ["ipc-closed-sync", 0, false, "ERR_IPC_CHANNEL_CLOSED", true],
        ["after-finished", 0, true, "EPIPE", false],
      ]) {
        const controller = new AbortController();
        let interruptAttempts = 0;
        let disconnected = false;
        const crossed = await runOwnedCommand("fixture", [], {
          cwd: root,
          env: posixEnv,
          log: join(root, ".git", `posix-crossed-stop-${label}.log`),
          signal: controller.signal,
        }, {
          platform: "linux",
          spawnOwner: (_program, args) => {
            const req = json(args.at(-1));
            const owner = new EventEmitter();
            owner.pid = 4330;
            owner.connected = true;
            owner.stderr = new PassThrough();
            let pendingFinished;
            owner.send = (message, callback) => {
              if (message.type === "interrupt") {
                interruptAttempts += 1;
                const err = Object.assign(new Error(`write ${errorCode}`), { code: errorCode });
                if (syncThrow) throw err;
                callback?.(err);
              }
            };
            owner.disconnect = () => {
              // Model real Node IPC `_disconnect()`: local disconnect drops
              // buffered unread frames from the receive side.
              disconnected = true;
              owner.connected = false;
              pendingFinished = undefined;
            };
            queueMicrotask(() => {
              const settled = {
                nonce: req.nonce, code: settledCode, signal: null, pid: 4331, interrupted: false,
                cleanup: { state: "reaped", trigger: "command-exit", pids: [4331] },
              };
              writeFileSync(req.ledger, JSON.stringify(settled));
              pendingFinished = { type: "finished", nonce: req.nonce, result: settled };
              if (!abortAfterFinished) controller.abort("late stop during close");
              if (pendingFinished) owner.emit("message", pendingFinished);
              if (abortAfterFinished) controller.abort("late stop after finished");
              owner.emit("close", 0, null);
            });
            return owner;
          },
        });
        assert.equal(crossed.code, settledCode);
        assert.equal(crossed.interrupted, false);
        assert.equal(crossed.error, undefined);
        assert.equal(crossed.cleanup.state, "reaped");
        assert.equal(interruptAttempts, abortAfterFinished ? 0 : 1);
        assert.equal(disconnected, false, `peer-closed ${errorCode} must not call local disconnect and drop unread finished`);
      }

      // Malformed/contradictory `finished` payloads (`null`, primitive, empty
      // object, truncated record, code-0 unresolved cleanup) and wrong-nonce
      // single/duplicate `finished` frames must send an invalid-response stop,
      // fail closed as unresolved, and never throw even when aborted.
      for (const [label, mode, withAbort] of [
        ["null", "null", false],
        ["primitive", "primitive", false],
        ["empty-object-aborted", "empty-object", true],
        ["truncated-record", "truncated", false],
        ["code0-unresolved", "code0-unresolved", false],
        ["code0-missing-pid", "code0-missing-pid", false],
        ["code0-null-pid", "code0-null-pid", false],
        ["code0-with-error", "code0-with-error", false],
        ["code0-signal", "code0-signal", false],
        ["code0-empty-signal", "code0-empty-signal", false],
        ["code1-empty-signal", "code1-empty-signal", false],
        ["code0-failure-trigger", "code0-failure-trigger", false],
        ["code0-bad-pids", "code0-bad-pids", false],
        ["code0-bad-pid-scope", "code0-bad-pid-scope", false],
        ["wrong-nonce-single", "wrong-nonce-single", false],
        ["wrong-nonce-duplicate", "wrong-nonce-duplicate", false],
      ]) {
        const controller = new AbortController();
        const outboundStops = [];
        const malformed = await runOwnedCommand("fixture", [], {
          cwd: root,
          env: posixEnv,
          log: join(root, ".git", `posix-malformed-finished-${label}.log`),
          ...(withAbort ? { signal: controller.signal } : {}),
        }, {
          platform: "linux",
          spawnOwner: (_program, args) => {
            const req = json(args.at(-1));
            const owner = new EventEmitter();
            owner.pid = 4332;
            owner.connected = true;
            owner.stderr = new PassThrough();
            owner.send = (message, callback) => {
              if (message?.type === "interrupt") outboundStops.push(message.reason);
              callback?.();
            };
            queueMicrotask(() => {
              const diskResult = mode === "truncated"
                ? { nonce: req.nonce, code: 0, cleanup: { state: "reaped" } }
                : mode === "code0-unresolved"
                  ? {
                    nonce: req.nonce, code: 0, signal: null, pid: 4333, interrupted: false,
                    cleanup: { state: "unresolved", trigger: "command-exit", pids: [] },
                  }
                  : mode === "code0-missing-pid"
                    ? {
                      nonce: req.nonce, code: 0, signal: null, interrupted: false,
                      cleanup: { state: "reaped", trigger: "command-exit", pids: [4333] },
                    }
                    : mode === "code0-null-pid"
                      ? {
                        nonce: req.nonce, code: 0, signal: null, pid: null, interrupted: false,
                        cleanup: { state: "reaped", trigger: "command-exit", pids: [4333] },
                      }
                      : mode === "code0-with-error"
                        ? {
                          nonce: req.nonce, code: 0, signal: null, pid: 4333, interrupted: false,
                          error: "unexpected error on zero exit",
                          cleanup: { state: "reaped", trigger: "command-exit", pids: [4333] },
                        }
                        : mode === "code0-signal" || mode === "code0-empty-signal"
                          ? {
                            nonce: req.nonce, code: 0, signal: mode === "code0-signal" ? "SIGTERM" : "", pid: 4333, interrupted: false,
                            cleanup: { state: "reaped", trigger: "command-exit", pids: [4333] },
                          }
                          : mode === "code1-empty-signal"
                            ? {
                              nonce: req.nonce, code: 1, signal: "", pid: 4333, interrupted: false,
                              cleanup: { state: "reaped", trigger: "command-exit", pids: [4333] },
                            }
                            : mode === "code0-failure-trigger"
                              ? {
                                nonce: req.nonce, code: 0, signal: null, pid: 4333, interrupted: false,
                                cleanup: { state: "reaped", trigger: "invalid-env", pids: [] },
                              }
                              : mode === "code0-bad-pids"
                                ? {
                                  nonce: req.nonce, code: 0, signal: null, pid: 4333, interrupted: false,
                                  cleanup: { state: "reaped", trigger: "command-exit", pids: ["not-a-pid"] },
                                }
                                : mode === "code0-bad-pid-scope"
                                  ? {
                                    nonce: req.nonce, code: 0, signal: null, pid: 4333, interrupted: false,
                                    cleanup: { state: "reaped", trigger: "command-exit", pids: [4333], pidScope: { bad: true } },
                                  }
                                  : {
                                    nonce: req.nonce, code: 0, signal: null, pid: 4333, interrupted: false,
                                    cleanup: { state: "reaped", trigger: "command-exit", pids: [4333] },
                                  };
              writeFileSync(req.ledger, JSON.stringify(diskResult));
              if (withAbort) controller.abort("aborted with malformed finished");
              if (mode === "null") {
                owner.emit("message", { type: "finished", nonce: req.nonce, result: null });
              } else if (mode === "primitive") {
                owner.emit("message", { type: "finished", nonce: req.nonce, result: "ok" });
              } else if (mode === "empty-object") {
                owner.emit("message", { type: "finished", nonce: req.nonce, result: {} });
              } else if (mode === "truncated" || mode.startsWith("code0-") || mode.startsWith("code1-")) {
                owner.emit("message", { type: "finished", nonce: req.nonce, result: diskResult });
              } else if (mode === "wrong-nonce-single") {
                owner.emit("message", { type: "finished", nonce: "wrong-nonce", result: diskResult });
              } else {
                owner.emit("message", { type: "finished", nonce: req.nonce, result: diskResult });
                owner.emit("message", { type: "finished", nonce: "wrong-nonce", result: diskResult });
              }
              owner.emit("close", 0, null);
            });
            return owner;
          },
        });
        assert.equal(malformed.code, 1);
        assert.equal(malformed.cleanup.state, "unresolved");
        assert.ok(
          outboundStops.includes("interrupt: invalid owner response"),
          `malformed ${label} must request invalid-owner stop`,
        );
        assert.match(
          malformed.error,
          mode.startsWith("wrong-nonce")
            ? /process owner nonce mismatch/u
            : /invalid process owner finished result/u,
        );
      }

      // Close without `finished`: a valid ledger recovers confirmed cleanup as
      // `reaped` (with lost-finished error) and strips unknown fields so
      // launcher-owned metadata (such as `processOwner`) cannot be clobbered,
      // while an invalid ledger-only file fails closed as `unresolved`.
      for (const [label, validLedger] of [["valid-ledger-only", true], ["invalid-ledger-only", false]]) {
        const ledgerOnly = await runOwnedCommand("fixture", [], {
          cwd: root,
          env: posixEnv,
          log: join(root, ".git", `posix-${label}.log`),
        }, {
          platform: "linux",
          spawnOwner: (_program, args) => {
            const req = json(args.at(-1));
            const owner = new EventEmitter();
            owner.pid = 4334;
            owner.connected = true;
            owner.stderr = new PassThrough();
            owner.send = (_message, callback) => callback?.();
            queueMicrotask(() => {
              const diskResult = validLedger
                ? {
                  nonce: req.nonce, code: 0, signal: null, pid: 4335, interrupted: false,
                  processOwner: null,
                  cleanup: { state: "reaped", trigger: "command-exit", pids: [4335] },
                }
                : {
                  nonce: req.nonce, code: 0, signal: "SIGTERM", pid: 4335, interrupted: false,
                  cleanup: { state: "reaped", trigger: "command-exit", pids: [4335] },
                };
              writeFileSync(req.ledger, JSON.stringify(diskResult));
              owner.emit("close", 0, null);
            });
            return owner;
          },
        });
        assert.equal(ledgerOnly.code, 1);
        assert.equal(ledgerOnly.cleanup.state, validLedger ? "reaped" : "unresolved");
        assert.equal("processOwner" in ledgerOnly, false, "unknown ledger fields must not leak into stage outcome");
        assert.match(
          ledgerOnly.error,
          validLedger
            ? /process owner finished message was lost/u
            : /missing or inconsistent process owner result/u,
        );
      }

      // A `finished` frame carrying unknown keys (`processOwner: null`) whose
      // ledger is missing must still strip unknown keys before resolving.
      {
        const missingLedger = await runOwnedCommand("fixture", [], {
          cwd: root,
          env: posixEnv,
          log: join(root, ".git", "posix-finished-missing-ledger-unknown-key.log"),
        }, {
          platform: "linux",
          spawnOwner: (_program, args) => {
            const req = json(args.at(-1));
            const owner = new EventEmitter();
            owner.pid = 4335;
            owner.connected = true;
            owner.stderr = new PassThrough();
            owner.send = (_message, callback) => callback?.();
            queueMicrotask(() => {
              owner.emit("message", {
                type: "finished",
                nonce: req.nonce,
                result: {
                  nonce: req.nonce, code: 0, signal: null, pid: 4336, interrupted: false,
                  processOwner: null,
                  cleanup: { state: "reaped", trigger: "command-exit", pids: [4336] },
                },
              });
              owner.emit("close", 0, null);
            });
            return owner;
          },
        });
        assert.equal(missingLedger.code, 1);
        assert.equal(missingLedger.cleanup.state, "unresolved");
        assert.equal("processOwner" in missingLedger, false, "unconfirmed finished frame must not leak unknown keys");
      }

      // A post-`finished` `started` frame after env delivery must be rejected
      // without invoking `onStart`.
      {
        let onStartCalled = false;
        const postFinish = await runOwnedCommand("cargo.exe", ["test"], {
          cwd: root,
          env: stageEnv,
          ownerEnv: posixEnv,
          log: join(root, ".git", "posix-started-after-finished.log"),
          onStart: () => { onStartCalled = true; },
        }, {
          platform: "linux",
          spawnOwner: (_program, args) => {
            const req = json(args.at(-1));
            const owner = new EventEmitter();
            owner.pid = 4336;
            owner.connected = true;
            owner.stderr = new PassThrough();
            owner.send = (message, callback) => {
              callback?.();
              if (message.type === "env") {
                queueMicrotask(() => {
                  const settled = {
                    nonce: req.nonce, code: 0, signal: null, pid: 4337, interrupted: false,
                    cleanup: { state: "reaped", trigger: "command-exit", pids: [4337] },
                  };
                  writeFileSync(req.ledger, JSON.stringify(settled));
                  owner.emit("message", { type: "finished", nonce: req.nonce, result: settled });
                  owner.emit("message", { type: "started", nonce: req.nonce, pid: 4337 });
                  owner.emit("close", 0, null);
                });
              }
            };
            queueMicrotask(() => {
              owner.emit("message", { type: "ready", nonce: req.nonce });
            });
            return owner;
          },
        });
        assert.equal(onStartCalled, false);
        assert.equal(postFinish.code, 1);
        assert.equal(postFinish.cleanup.state, "reaped");
        assert.match(postFinish.error, /process owner started after finished/u);
      }

      // Windows parity: pre-bootstrap `code: 0` finished is rejected without
      // admission, pre-bootstrap nonzero finished is preserved, a subsequent
      // `bootstrap` after `finished` never admits env or updates `bootstrapPid`,
      // and a post-bootstrap wrong-nonce `finished` rejects with OwnerCleanupPending.
      for (const [label, exitCode, emitLateBootstrap] of [
        ["win-pre-bootstrap-code0", 0, false],
        ["win-pre-bootstrap-code7", 7, false],
        ["win-finished-then-bootstrap-code0", 0, true],
        ["win-finished-then-bootstrap-code7", 7, true],
      ]) {
        const stdinChunks = [];
        const observedBootstrapPids = [];
        const winPre = await runOwnedCommand("fixture", [], {
          cwd: root,
          env: stageEnv,
          log: join(root, ".git", `${label}.log`),
          onOwner: ({ bootstrapPid }) => {
            if (bootstrapPid !== undefined) observedBootstrapPids.push(bootstrapPid);
          },
        }, {
          platform: "win32",
          spawnOwner: (_program, args) => {
            const req = json(args.at(-1));
            const owner = new EventEmitter();
            owner.pid = 4338;
            owner.stdin = new PassThrough();
            owner.stdout = new PassThrough();
            owner.stderr = new PassThrough();
            owner.stdin.on("data", (chunk) => stdinChunks.push(chunk.toString("utf8")));
            queueMicrotask(() => {
              const result = {
                nonce: req.nonce, code: exitCode, ...(exitCode === 0 ? { pid: 4342 } : {}), interrupted: false,
                cleanup: { state: "reaped", trigger: exitCode === 0 ? "command-exit" : "startup-failure", pids: [] },
              };
              owner.stdout.write(`TERMAL_OWNER ${JSON.stringify({ type: "finished", nonce: req.nonce, result })}\n`);
              if (emitLateBootstrap) {
                owner.stdout.write(`TERMAL_OWNER ${JSON.stringify({ type: "bootstrap", nonce: req.nonce, pid: 4341 })}\n`);
              }
              owner.emit("close", 0, null);
            });
            return owner;
          },
        });
        assert.deepEqual(observedBootstrapPids, [], "late bootstrap after finished must never invoke onOwner");
        assert.equal(
          stdinChunks.join("").includes("TERMAL_SECRET_FIXTURE"),
          false,
          "late bootstrap after finished must never write stage env to stdin",
        );
        if (exitCode === 0) {
          assert.equal(winPre.code, 1);
          assert.equal(winPre.cleanup.state, "unresolved");
          assert.match(winPre.error, /completed before environment delivery/u);
        } else if (emitLateBootstrap) {
          assert.equal(winPre.code, 1);
          assert.equal(winPre.cleanup.state, "unresolved");
          assert.match(winPre.error, /bootstrapped after finished/u);
        } else {
          assert.equal(winPre.code, 7);
          assert.equal(winPre.cleanup.state, "reaped");
          assert.equal(winPre.error, undefined);
        }
      }
      await assert.rejects(
        runOwnedCommand("fixture", [], {
          cwd: root,
          env: stageEnv,
          log: join(root, ".git", "win-post-bootstrap-wrong-nonce-finished.log"),
        }, {
          platform: "win32",
          spawnOwner: (_program, args) => {
            const req = json(args.at(-1));
            const owner = new EventEmitter();
            owner.pid = 4339;
            owner.stdin = new PassThrough();
            owner.stdout = new PassThrough();
            owner.stderr = new PassThrough();
            queueMicrotask(() => {
              owner.stdout.write(`TERMAL_OWNER ${JSON.stringify({ type: "bootstrap", nonce: req.nonce, pid: 4340 })}\n`);
              const result = {
                nonce: req.nonce, code: 0, pid: 4342, interrupted: false,
                cleanup: { state: "reaped", trigger: "command-exit", pids: [] },
              };
              writeFileSync(req.ledger, JSON.stringify(result));
              owner.stdout.write(`TERMAL_OWNER ${JSON.stringify({ type: "finished", nonce: "wrong-nonce", result })}\n`);
              owner.emit("close", 0, null);
            });
            return owner;
          },
        }),
        /native process owner pid 4340 has no confirmed cleanup ledger: process owner nonce mismatch/u,
      );

      // A duplicate `ready` fails the stage while preserving a confirmed reaped
      // ledger; a ledger that disagrees with received `finished` stays unresolved.
      for (const ledgerMatches of [true, false]) {
        const dupSent = [];
        const dupOutcome = await runOwnedCommand("cargo.exe", ["test"], {
          cwd: root,
          env: stageEnv,
          ownerEnv: posixEnv,
          log: join(root, ".git", `posix-env-duplicate-ready-${ledgerMatches ? "confirmed" : "mismatch"}.log`),
        }, {
          platform: "linux",
          spawnOwner: (_program, args) => {
            const req = json(args.at(-1));
            const owner = new EventEmitter();
            owner.pid = 4325;
            owner.connected = true;
            owner.stderr = new PassThrough();
            owner.send = (message, callback) => {
              dupSent.push(message.type);
              callback?.();
              if (message.type === "env") {
                queueMicrotask(() => {
                  owner.emit("message", { type: "ready", nonce: req.nonce });
                });
              } else if (message.type === "interrupt") {
                queueMicrotask(() => {
                  const ipcResult = {
                    nonce: req.nonce, code: 1, signal: null, pid: null, interrupted: true,
                    cleanup: { state: "reaped", trigger: message.reason, pids: [] },
                  };
                  const diskResult = ledgerMatches
                    ? ipcResult
                    : {
                      ...ipcResult, code: 0, pid: 4326, interrupted: false,
                      cleanup: { state: "reaped", trigger: "command-exit", pids: [] },
                    };
                  writeFileSync(req.ledger, JSON.stringify(diskResult));
                  owner.emit("message", { type: "finished", nonce: req.nonce, result: ipcResult });
                  owner.emit("close", 0, null);
                });
              }
            };
            queueMicrotask(() => {
              owner.emit("message", { type: "ready", nonce: req.nonce });
            });
            return owner;
          },
        });
        assert.deepEqual(dupSent, ["env", "interrupt"]);
        assert.equal(dupOutcome.code, 1);
        assert.equal(dupOutcome.cleanup.state, ledgerMatches ? "reaped" : "unresolved");
        assert.match(dupOutcome.error, /unexpected process owner readiness/u);
      }

      // Premature `started`, `code: 0` completion, `finished`-then-`ready`, or
      // ledger-only `command-exit` before POSIX env delivery must be rejected
      // without invoking `onStart` or ever delivering `env`. Genuine
      // pre-admission interruption cleanup (`started` -> `interrupt` -> reaped
      // interrupt ledger) settles `reaped`, while premature `command-exit`
      // records stay `unresolved`.
      for (const premature of [
        "started",
        "finished",
        "finished-then-ready",
        "ledger-only-code0",
        "ledger-only-command-exit-code1",
      ]) {
        let onStartCalled = false;
        const sentTypes = [];
        const prematureOutcome = await runOwnedCommand("cargo.exe", ["test"], {
          cwd: root,
          env: stageEnv,
          ownerEnv: posixEnv,
          log: join(root, ".git", `posix-env-premature-${premature}.log`),
          onStart: () => { onStartCalled = true; },
        }, {
          platform: "linux",
          spawnOwner: (_program, args) => {
            const req = json(args.at(-1));
            const owner = new EventEmitter();
            owner.pid = 4326;
            owner.connected = true;
            owner.stderr = new PassThrough();
            let closed = false;
            owner.send = (message, callback) => {
              sentTypes.push(message?.type);
              callback?.();
              if (message?.type === "interrupt" && !closed) {
                if (premature === "started") {
                  closed = true;
                  queueMicrotask(() => {
                    const result = {
                      nonce: req.nonce, code: 1, signal: null, pid: null, interrupted: true,
                      cleanup: { state: "reaped", trigger: "interrupt: invalid owner response", pids: [] },
                    };
                    writeFileSync(req.ledger, JSON.stringify(result));
                    owner.emit("message", { type: "finished", nonce: req.nonce, result });
                    owner.emit("close", 0, null);
                  });
                } else if (premature === "finished-then-ready" && sentTypes.filter((t) => t === "interrupt").length >= 2) {
                  closed = true;
                  queueMicrotask(() => owner.emit("close", 0, null));
                }
              }
            };
            queueMicrotask(() => {
              if (premature === "started") {
                owner.emit("message", { type: "started", nonce: req.nonce, pid: 4327 });
              } else if (premature.startsWith("ledger-only-")) {
                const result = {
                  nonce: req.nonce,
                  code: premature === "ledger-only-code0" ? 0 : 1,
                  signal: null,
                  pid: 4327,
                  interrupted: false,
                  cleanup: { state: "reaped", trigger: "command-exit", pids: [4327] },
                };
                writeFileSync(req.ledger, JSON.stringify(result));
                owner.emit("close", 0, null);
              } else {
                const result = {
                  nonce: req.nonce, code: 0, signal: null, pid: 4327, interrupted: false,
                  cleanup: { state: "reaped", trigger: "command-exit", pids: [4327] },
                };
                writeFileSync(req.ledger, JSON.stringify(result));
                owner.emit("message", { type: "finished", nonce: req.nonce, result });
                if (premature === "finished-then-ready") {
                  owner.emit("message", { type: "ready", nonce: req.nonce });
                } else {
                  owner.emit("close", 0, null);
                }
              }
            });
            return owner;
          },
        });
        assert.equal(onStartCalled, false);
        assert.equal(sentTypes.includes("env"), false, "must never deliver env after premature terminal frame");
        assert.equal(
          sentTypes.includes("interrupt"),
          !premature.startsWith("ledger-only-"),
          "must send interrupt on premature live frame order violation",
        );
        assert.equal(prematureOutcome.code, 1);
        assert.equal(prematureOutcome.cleanup.state, premature === "started" ? "reaped" : "unresolved");
        assert.match(prematureOutcome.error, premature === "started"
          ? /started before environment delivery/u
          : /completed before environment delivery/u);
      }

      // Omitting `env` while providing `ownerEnv` must resolve effective env
      // from `process.env` rather than sending `env: undefined` over IPC.
      const omittedSent = [];
      const omittedOutcome = await runOwnedCommand("cargo.exe", ["test"], {
        cwd: root,
        ownerEnv: posixEnv,
        log: join(root, ".git", "posix-env-omitted-stage-env.log"),
      }, {
        platform: "linux",
        spawnOwner: (_program, args) => {
          const req = json(args.at(-1));
          const owner = new EventEmitter();
          owner.pid = 4328;
          owner.connected = true;
          owner.stderr = new PassThrough();
          owner.send = (message, callback) => {
            omittedSent.push(message);
            callback?.();
            if (message.type === "env") {
              queueMicrotask(() => {
                const result = {
                  nonce: req.nonce, code: 0, signal: null, pid: 4329, interrupted: false,
                  cleanup: { state: "reaped", trigger: "command-exit", pids: [4329] },
                };
                writeFileSync(req.ledger, JSON.stringify(result));
                owner.emit("message", { type: "finished", nonce: req.nonce, result });
                owner.emit("close", 0, null);
              });
            }
          };
          queueMicrotask(() => {
            owner.emit("message", { type: "ready", nonce: req.nonce });
          });
          return owner;
        },
      });
      assert.equal(omittedOutcome.code, 0, omittedOutcome.error);
      assert.equal(omittedSent.length, 1);
      assert.equal(omittedSent[0].type, "env");
      assert.equal(typeof omittedSent[0].env, "object");
      assert.notEqual(omittedSent[0].env, process.env, "omitted stage env must be snapshotted before spawn");
      assert.equal(
        JSON.stringify(omittedSent[0].env) === JSON.stringify(process.env),
        true,
        "omitted stage env must serialize identically to ambient process.env",
      );

      // Mutating the caller's stage `env` object after `runOwnedCommand` starts
      // but before `ready` arrives must not leak into the IPC `env` snapshot.
      {
        const mutableStageEnv = { ...stageEnv };
        const snapshotSent = [];
        const snapshotOutcome = await runOwnedCommand("cargo.exe", ["test"], {
          cwd: root,
          env: mutableStageEnv,
          ownerEnv: posixEnv,
          log: join(root, ".git", "posix-env-snapshot-mutation.log"),
        }, {
          platform: "linux",
          spawnOwner: (_program, args) => {
            const req = json(args.at(-1));
            const owner = new EventEmitter();
            owner.pid = 4343;
            owner.connected = true;
            owner.stderr = new PassThrough();
            owner.send = (message, callback) => {
              snapshotSent.push(message);
              callback?.();
              if (message.type === "env") {
                queueMicrotask(() => {
                  const result = {
                    nonce: req.nonce, code: 0, signal: null, pid: 4344, interrupted: false,
                    cleanup: { state: "reaped", trigger: "command-exit", pids: [4344] },
                  };
                  writeFileSync(req.ledger, JSON.stringify(result));
                  owner.emit("message", { type: "finished", nonce: req.nonce, result });
                  owner.emit("close", 0, null);
                });
              }
            };
            mutableStageEnv.TERMAL_POST_CALL_MUTATION = "late-value";
            mutableStageEnv.NODE_COMPILE_CACHE = "C:\\t\\termal\\mutated-after-call";
            queueMicrotask(() => {
              owner.emit("message", { type: "ready", nonce: req.nonce });
            });
            return owner;
          },
        });
        assert.equal(snapshotOutcome.code, 0, snapshotOutcome.error);
        assert.equal(snapshotSent.length, 1);
        assert.equal(snapshotSent[0].type, "env");
        assert.equal("TERMAL_POST_CALL_MUTATION" in snapshotSent[0].env, false);
        assert.deepEqual(snapshotSent[0].env, stageEnv);
      }
    });
  });

  test("focused lifecycle: POSIX owner awaiting env spawns only after IPC env and honors pre-env stop or bad env", async () => {
    {
      const parent = new EventEmitter();
      parent.connected = true;
      parent.pid = 1;
      parent.env = { NODE_COMPILE_CACHE: "/tmp/termal/node-compile-cache" };
      parent.disconnect = () => { parent.connected = false; parent.emit("disconnect"); };
      const sent = [];
      parent.send = (message, callback) => { sent.push(message); callback?.(); };
      const child = new EventEmitter();
      child.pid = 22;
      child.unref = () => {};
      let spawnedEnv;
      let spawnCount = 0;
      const owner = startPosixOwner({
        command: "cargo.exe", args: ["test"], cwd: "/tmp/repo", cleanupBudgetMs: 5000, nonce: "env-nonce", awaitEnv: true,
      }, {
        parent,
        spawnCommand: (_command, _args, options) => {
          spawnCount += 1;
          spawnedEnv = options.env;
          return child;
        },
        openLog: () => 7,
        closeLog: () => {},
        killGroup: () => {},
        groupAlive: () => false,
        persist: () => {},
      });
      assert.equal(spawnCount, 0, "must wait for IPC env before spawning child");
      assert.deepEqual(sent, [{ type: "ready", nonce: "env-nonce" }]);
      const childEnv = {
        NODE_COMPILE_CACHE: "C:\\t\\termal\\node-compile-cache",
        WSLENV: "TEMP:NODE_COMPILE_CACHE",
      };
      parent.emit("message", { type: "env", nonce: "env-nonce", env: childEnv });
      // Duplicate env after spawn must be ignored.
      parent.emit("message", { type: "env", nonce: "env-nonce", env: { IGNORED: "1" } });
      assert.equal(spawnCount, 1);
      assert.deepEqual(spawnedEnv, childEnv);
      child.emit("spawn");
      child.emit("exit", 0, null);
      const result = await owner.finish("joined");
      assert.equal(result.code, 0);
      assert.equal(result.interrupted, false);
      assert.equal(result.cleanup.state, "reaped");
    }

    for (const failureMode of [
      "interrupt",
      "wrong-nonce",
      "array-env",
      "empty-key",
      "equals-key",
      "non-string-value",
      "nul-value",
    ]) {
      const parent = new EventEmitter();
      parent.connected = true;
      parent.pid = 1;
      parent.env = { NODE_COMPILE_CACHE: "/tmp/termal/node-compile-cache" };
      parent.disconnect = () => { parent.connected = false; parent.emit("disconnect"); };
      parent.send = (_message, callback) => callback?.();
      let spawnCount = 0;
      const persisted = [];
      const owner = startPosixOwner({
        command: "cargo.exe", args: ["test"], cwd: "/tmp/repo", cleanupBudgetMs: 5000, nonce: "env-nonce", awaitEnv: true,
      }, {
        parent,
        spawnCommand: () => { spawnCount += 1; return new EventEmitter(); },
        openLog: () => 7,
        closeLog: () => {},
        killGroup: () => {},
        groupAlive: () => false,
        persist: (entry) => persisted.push(entry),
      });
      if (failureMode === "interrupt") {
        parent.emit("message", { type: "interrupt", reason: "cancelled before env" });
        // A late env arriving after shutdown started must be ignored.
        parent.emit("message", { type: "env", nonce: "env-nonce", env: { FOO: "bar" } });
      } else if (failureMode === "wrong-nonce") {
        parent.emit("message", { type: "env", nonce: "wrong-nonce", env: { FOO: "bar" } });
      } else if (failureMode === "array-env") {
        parent.emit("message", { type: "env", nonce: "env-nonce", env: ["FOO=bar"] });
      } else if (failureMode === "empty-key") {
        parent.emit("message", { type: "env", nonce: "env-nonce", env: { "": "bar" } });
      } else if (failureMode === "equals-key") {
        parent.emit("message", { type: "env", nonce: "env-nonce", env: { "A=B": "bar" } });
      } else if (failureMode === "non-string-value") {
        parent.emit("message", { type: "env", nonce: "env-nonce", env: { BAD: { nested: true } } });
      } else {
        parent.emit("message", { type: "env", nonce: "env-nonce", env: { SECRET: "top\0secret" } });
      }
      const result = await owner.finish("joined");
      assert.equal(spawnCount, 0, "must never spawn child on pre-env stop or invalid env");
      assert.equal(result.code, 1);
      assert.equal(result.cleanup.state, "reaped");
      assert.deepEqual(persisted, [result]);
      if (failureMode === "interrupt") {
        assert.equal(result.interrupted, true);
        assert.equal(result.cleanup.trigger, "cancelled before env");
      } else {
        assert.equal(result.interrupted, false);
        assert.equal(result.cleanup.trigger, "invalid-env");
        assert.match(result.error, /invalid process owner environment/u);
        assert.equal(JSON.stringify(persisted).includes("top"), false);
      }
    }

    // A synchronous spawnCommand throw must settle as a redacted spawn-failure
    // ledger without leaking secret values from the thrown message.
    {
      const parent = new EventEmitter();
      parent.connected = true;
      parent.pid = 1;
      parent.env = { NODE_COMPILE_CACHE: "/tmp/termal/node-compile-cache" };
      parent.disconnect = () => { parent.connected = false; parent.emit("disconnect"); };
      parent.send = (_message, callback) => callback?.();
      const persisted = [];
      const owner = startPosixOwner({
        command: "cargo.exe", args: ["test"], cwd: "/tmp/repo", cleanupBudgetMs: 5000, nonce: "env-nonce", awaitEnv: true,
      }, {
        parent,
        spawnCommand: () => {
          throw Object.assign(new TypeError("invalid env secret-token-value"), { code: "ERR_INVALID_ARG_VALUE" });
        },
        openLog: () => 7,
        closeLog: () => {},
        killGroup: () => {},
        groupAlive: () => false,
        persist: (entry) => persisted.push(entry),
      });
      parent.emit("message", { type: "env", nonce: "env-nonce", env: { FOO: "bar" } });
      const result = await owner.finish("joined");
      assert.equal(result.code, 1);
      assert.equal(result.interrupted, false);
      assert.equal(result.cleanup.state, "reaped");
      assert.equal(result.cleanup.trigger, "spawn-failure");
      assert.equal(result.error, "process owner failed to spawn command (ERR_INVALID_ARG_VALUE)");
      assert.equal(JSON.stringify(persisted).includes("secret-token-value"), false);
    }
  });
  });

  test("focused lifecycle: failed stall and resume saves recover without more output and allow episode two", async (t) => {
    await lifecycleRepository(t, async (root) => {
      const log = join(root, ".git", "observer.log"); writeFileSync(log, "");
      let clock = 0, fail = true;
      const observations = [], errors = [];
      const entry = {}, result = { stages: [entry] };
      t.mock.timers.enable({ apis: ["setInterval"] });
      const stop = watchCommandProgress({ log, pid: 1, runId: "fixture", stage: "focused",
        observe: (event) => saveProgressObservation("fixture", result, entry, event, () => {
          if (fail) throw new Error("fixture save refused"); observations.push(entry.stall);
        }),
      }, { now: () => clock, stallAfterMs: 5000, onObserverError: (error) => errors.push(error.message) });
      try {
        clock = 5000;
        assert.doesNotThrow(() => t.mock.timers.tick(1000));
        assert.deepEqual(errors, ["fixture save refused"]);
        assert.equal(entry.stall, undefined, "a later save must not persist an unreported stall");
        fail = false; t.mock.timers.tick(1000);
        assert.equal(observations[0].episode, 1);
        assert.equal(observations[0].state, "stalled");
        writeFileSync(log, "new output"); clock = 6000; fail = true;
        assert.doesNotThrow(() => t.mock.timers.tick(1000));
        assert.equal(errors.length, 2);
        assert.equal(entry.stall.state, "stalled", "failed resume must restore the last committed observation");
        // No new bytes after the failed resume. A later poll must deliver it.
        fail = false; clock = 7000; t.mock.timers.tick(1000);
        assert.equal(observations[1].state, "resumed");
        clock = 11000; t.mock.timers.tick(4000);
        assert.deepEqual(observations.map(({ state, episode }) => ({ state, episode })), [
          { state: "stalled", episode: 1 }, { state: "resumed", episode: 1 }, { state: "stalled", episode: 2 },
        ]);
        unlinkSync(log); t.mock.timers.tick(3000);
        assert.equal(observations.filter(({ state }) => state === "unknown").length, 1);
        writeFileSync(log, "readable again"); t.mock.timers.tick(1000);
        unlinkSync(log); t.mock.timers.tick(3000);
        assert.equal(observations.filter(({ state }) => state === "unknown").length, 2);
      } finally { stop(); t.mock.timers.reset(); }
    });
  });
  test("focused lifecycle: the default inactivity threshold is fifteen minutes, with one notice per quiet episode", async (t) => {
    await lifecycleRepository(t, async (root) => {
      const log = join(root, ".git", "default-threshold.log"); writeFileSync(log, "");
      let clock = 0;
      const observations = [];
      const seen = () => observations.map(({ state, episode, inactiveMs }) => ({ state, episode, inactiveMs }));
      t.mock.timers.enable({ apis: ["setInterval"] });
      // No stallAfterMs here: this is the threshold the launcher itself uses.
      const stop = watchCommandProgress({ log, pid: 1, runId: "fixture", stage: "focused",
        observe: (event) => { observations.push(event); },
      }, { now: () => clock });
      try {
        clock = 899999; t.mock.timers.tick(1000);
        assert.deepEqual(seen(), [], "no notice before fifteen minutes without new bytes");
        clock = 900000; t.mock.timers.tick(1000);
        assert.deepEqual(seen(), [{ state: "stalled", episode: 1, inactiveMs: 900000 }]);
        clock = 2700000; t.mock.timers.tick(3000);
        assert.equal(observations.length, 1, "one notice for the whole quiet episode");
        writeFileSync(log, "new output"); clock = 2701000; t.mock.timers.tick(1000);
        assert.deepEqual(seen()[1], { state: "resumed", episode: 1, inactiveMs: 0 });
        clock = 2701000 + 899999; t.mock.timers.tick(1000);
        assert.equal(observations.length, 2, "new output starts a new fifteen-minute interval");
        clock = 2701000 + 900000; t.mock.timers.tick(1000);
        assert.deepEqual(seen()[2], { state: "stalled", episode: 2, inactiveMs: 900000 });
        assert.equal(observations.length, 3);
      } finally { stop(); t.mock.timers.reset(); }
    });
  });
  test("focused lifecycle: a concurrent stop and command exit preserve the first outcome and reap the grandchild", async (t) => {
    await lifecycleRepository(t, async (root, sourceEnv) => {
      const env = { ...sourceEnv };
      delete env.NODE_TEST_CONTEXT;
      const tree = processTree(t, root, env);
      const controller = new AbortController();
      const runDir = await createRun({ root, stages: [{
        name: "focused", command: process.execPath, args: tree.commandArgs,
      }] }, env);
      const running = executeRun(runDir, env, { signal: controller.signal });
      try {
        const pids = await tree.ready(running);
        t.diagnostic(`owned command=${pids.command}, grandchild=${pids.grandchild}; unrelated sibling=${pids.sibling}`);
        controller.abort("fixture interrupt");
        controller.abort("crossed second interrupt");
        // The owner can observe either event first. This only releases the
        // command; the grandchild must still be reaped by the owner.
        tree.release("command");
        const result = await running;
        assert.equal(tree.state("grandchild", pids.grandchild), "gone",
          `launcher returned with its real grandchild ${pids.grandchild} still alive`);
        assert.equal(tree.state("sibling", pids.sibling), "alive", "an unrelated process must survive");
        const [stage] = result.stages;
        const owner = json(stage.processOwner.ledger);
        assert.equal(owner.nonce, stage.processOwner.nonce);
        assert.equal(owner.pid, pids.command);
        assert.equal(stage.pid, pids.command);
        assert.equal(owner.cleanup.state, "reaped");
        assert.equal(stage.cleanup.state, "reaped");

        const exitedFirst = owner.cleanup.trigger === "command-exit";
        if (!exitedFirst) {
          assert.match(owner.cleanup.trigger, /^interrupt(?:$|: fixture interrupt$)/u);
          assert.equal(stage.cleanup.ownerTrigger, owner.cleanup.trigger);
        }
        const expectedState = exitedFirst ? "passed" : "failed";
        const expectedCode = exitedFirst ? 0 : 1;
        assert.equal(owner.interrupted, !exitedFirst);
        assert.equal(owner.code, expectedCode);
        assert.equal(stage.interrupted, !exitedFirst);
        assert.equal(stage.code, expectedCode);
        assert.equal(stage.state, expectedState);
        assert.equal(stage.cleanup.trigger, exitedFirst ? "command-exit" : "interrupt: fixture interrupt");
        assert.equal(result.state, expectedState);
        assert.equal(result.exitCode, expectedCode);

        const saved = json(join(runDir, "results.json"));
        assert.equal(saved.state, expectedState);
        assert.equal(saved.exitCode, expectedCode);
        assert.deepEqual(saved.stages[0].cleanup, stage.cleanup);
        assert.equal(saved.stages[0].interrupted, !exitedFirst);
        assert.match(await summarize(runDir), /cleanup=reaped/u);
      } finally {
        tree.release("command");
        tree.release("grandchild");
        await running;
        await tree.cleanup();
      }
    });
  });

  test("focused lifecycle: a quiet live test reports a stall, progress resets it, and it never terminates the run", async (t) => {
    await lifecycleRepository(t, async (root, sourceEnv) => {
      const env = { ...sourceEnv };
      delete env.NODE_TEST_CONTEXT;
      const tree = processTree(t, root, env);
      const runDir = await createRun({ root, stages: [{
        name: "focused", command: process.execPath, args: tree.commandArgs,
      }] }, env);
      let clock = 0;
      const notices = [];
      let markWatching;
      const watching = new Promise((done) => { markWatching = done; });
      t.mock.timers.enable({ apis: ["setInterval"] });
      const running = executeRun(runDir, env, {
        progress: {
          now: () => clock, stallAfterMs: 5000, pollMs: 1000,
          onWatching: markWatching,
          notify: (observation) => { notices.push(observation); },
        },
      });
      try {
        const pids = await tree.ready(running);
        await watching; // The command's pid file alone does not prove installation.
        // Consume the initial readiness output before advancing inactivity.
        t.mock.timers.tick(1000);
        clock = 5000;
        t.mock.timers.tick(5000);
        const stalled = json(join(runDir, "results.json"));
        assert.equal(stalled.stages[0].stall?.state, "stalled",
          "a quiet active test must leave a durable stall observation");
        assert.equal(stalled.state, "running");
        assert.equal(tree.state("command", pids.command), "alive");
        assert.equal(tree.state("grandchild", pids.grandchild), "alive");
        assert.equal(notices.length, 1, "one notice, not one per polling tick");
        assert.equal(notices[0].pid, pids.command);
        assert.equal(notices[0].runId, stalled.runId);
        assert.equal(notices[0].stage, "focused");
        assert.equal(notices[0].inactiveMs, 5000);
        assert.equal(notices[0].log, join(runDir, "focused.log"));
        assert.match(await summarize(runDir), /progress=stalled episode=1 inactive-ms=5000/u);
        writeFileSync(tree.path("request-progress"), "progress");
        await waitForFile(tree.path("progress-written"), t.signal);
        clock = 6000;
        t.mock.timers.tick(1000);
        assert.equal(json(join(runDir, "results.json")).stages[0].stall.state, "resumed");
        assert.match(await summarize(runDir), /progress=resumed episode=1 inactive-ms=0/u);
        clock = 10000;
        t.mock.timers.tick(4000);
        assert.equal(notices.length, 1, "recent output must suppress a stall");
        clock = 11000;
        t.mock.timers.tick(1000);
        assert.equal(notices.length, 2, "a later quiet episode is visible");
        assert.equal(json(join(runDir, "results.json")).state, "running");
      } finally {
        t.mock.timers.reset();
        tree.release("command");
        tree.release("grandchild");
        await running;
        await tree.cleanup();
      }
    });
  });

  const cancellationWitnesses = [
    ["launcher cancel ends a real stalled FULL child tree and leaves the next stage unrun", true],
    ["launcher plain cancel ends a live child tree without waiting for a stall", false],
  ];
  const settledWitnesses = [
    ["launcher late cancellation preserves a settled command failure (ledger only)", false, false],
    ["launcher late cancellation preserves a settled command failure (finished delivered)", true, false],
    ["launcher stalled cancellation leaves later stages after its command settled", true, true],
  ];
  for (const [title, finishedDelivered, stalled] of settledWitnesses) {
    test(title, async (t) => {
      await lifecycleRepository(t, async (root, env) => {
        const stages = [stage("focused")];
        if (stalled) stages.push(stage("next"));
        const runDir = await createRun({ root, stages }, env);
        const request = json(join(runDir, "request.json"));
        const controller = new AbortController();
        const key = randomBytes(32).toString("hex");
        const published = Promise.withResolvers();
        let clock = 0;
        let ownerSignal;
        t.mock.timers.enable({ apis: ["setInterval"] });
        const running = executeRun(runDir, env, {
          cancellationController: controller, cancellationKey: key,
          progress: { now: () => clock, stallAfterMs: 5000, notify: () => {} },
          ownedCommand: (command, args, options) => {
            if (options.log.endsWith("next.log")) return runOwnedCommand(command, args, options);
            ownerSignal = options.signal;
            return runOwnedCommand(command, args, {
              ...options,
              env: { ...options.env, NODE_COMPILE_CACHE: "/tmp/termal-fixture-cache" },
            }, {
              platform: "linux",
              spawnOwner: (_program, ownerArgs) => {
                const { nonce, ledger } = json(ownerArgs.at(-1));
                const owner = new EventEmitter();
                owner.pid = 2;
                owner.connected = true;
                owner.stderr = new PassThrough();
                owner.send = (_message, callback) => callback();
                const result = { nonce, code: stalled ? 0 : 7, signal: null, pid: 3, interrupted: false,
                  cleanup: { state: "reaped", trigger: "command-exit", pids: [] } };
                const finish = () => owner.emit("message", { type: "finished", nonce, result });
                queueMicrotask(() => {
                  if (stalled) {
                    owner.emit("message", { type: "started", nonce, pid: 3 });
                    clock = 5000;
                    t.mock.timers.tick(1000);
                  }
                  writeFileSync(ledger, JSON.stringify(result));
                  if (finishedDelivered) finish();
                  published.resolve(() => {
                    if (!finishedDelivered) finish();
                    owner.emit("close", 0, null);
                  });
                });
                return owner;
              },
            });
          },
        });
        const close = await Promise.race([published.promise, running.then((result) => {
          throw new Error("launcher ended before owner settlement: " + result.error);
        })]);
        let result;
        try {
          requestRunCancellation(runDir, request, json(join(runDir, "results.json")), key, stalled);
          t.mock.timers.tick(250);
          assert.equal(ownerSignal.aborted, true, "cancellation must cross the owner close");
          assert.equal(controller.signal.aborted, !stalled);
        } finally {
          close();
          result = await running;
          t.mock.timers.reset();
        }
        assert.equal(result.exitCode, stalled ? 0 : 7);
        assert.equal(result.stages[0].code, stalled ? 0 : 7);
        assert.equal(result.stages[0].interrupted, false);
        assert.equal(result.stages[0].cleanup.trigger, "command-exit");
        assert.equal(result.cancelled, undefined);
        assert.equal(result.interrupted, undefined);
        const summary = await summarize(runDir);
        if (stalled) {
          assert.equal(result.stages[1].state, "passed");
          assert.match(summary, /^PASS /u);
          assert.doesNotMatch(summary, /INVESTIGATION REQUIRED/u);
        } else {
          assert.match(summary, /^FAIL /u);
          assert.match(summary, /INVESTIGATION REQUIRED/u);
        }
      });
    });
  }
  for (const [title, useStall] of cancellationWitnesses) test(title, async (t) => {
    await lifecycleRepository(t, async (root, sourceEnv) => {
      const env = { ...sourceEnv };
      delete env.NODE_TEST_CONTEXT;
      if (useStall) Object.assign(env, writeUiBootstrapFixture(root, join(root, ".git")));
      const tree = processTree(t, root, env);
      const stages = [{
        name: "cancellation-witness", command: process.execPath, args: tree.commandArgs,
      }];
      if (useStall) stages.push(stage("next"));
      const runDir = await createRun({ root, full: useStall, detached: useStall, stages }, env);
      const launcher = fileURLToPath(new URL("./test-launcher.mjs", import.meta.url));
      const key = randomBytes(32).toString("hex");
      const probe = tree.path("check-cancel-git-env.mjs");
      const gitSeen = tree.path("cancel-git-seen");
      writeFileSync(probe, [
        'import child from "node:child_process";',
        'import { appendFileSync } from "node:fs";',
        'import { syncBuiltinESMExports } from "node:module";',
        'const original = child.spawnSync;',
        'child.spawnSync = (command, args, options) => {',
        '  if (command === "git") {',
        `    if (Object.keys(options.env).some((name) => name.toUpperCase() === ${JSON.stringify(cancelKeyEnvironment)})) throw new Error("Git inherited cancellation authority");`,
        `    appendFileSync(${JSON.stringify(gitSeen)}, "git\\n");`,
        '  }',
        '  return original(command, args, options);',
        '};',
        'syncBuiltinESMExports();',
      ].join("\n"));
      const request = (providedKey, ...options) => spawnSync(process.execPath,
        [launcher, "cancel", ...options, runDir], {
          cwd: root, env: { ...env, [cancelKeyEnvironment]: providedKey,
            NODE_OPTIONS: `${env.NODE_OPTIONS ?? ""} --import=${pathToFileURL(probe).href}`.trim() },
          encoding: "utf8",
        });
      let clock = 0;
      const controller = new AbortController();
      let markWatching;
      const watching = new Promise((done) => { markWatching = done; });
      t.mock.timers.enable({ apis: ["setInterval"] });
      const running = executeRun(runDir, env, {
        cancellationController: controller,
        cancellationKey: key,
        ...(useStall ? { diskSpace: { statfs: () => ({ bavail: 200n * 1024n ** 3n, bsize: 1n }) } } : {}),
        progress: {
          now: () => clock, stallAfterMs: 5000, pollMs: 1000,
          onWatching: markWatching, notify: () => {},
        },
      });
      try {
        const pids = await tree.ready(running);
        await watching;
        const publicDigest = json(join(runDir, "results.json")).cancellationKeyDigest;
        assert.notEqual(publicDigest, key);
        const outsider = request(publicDigest);
        assert.equal(outsider.status, 1);
        assert.match(outsider.stderr, /requires the launch key/u);
        const controlPath = join(runDir, "cancel-request.json");
        mkdirSync(controlPath);
        t.mock.timers.tick(250);
        assert.equal(controller.signal.aborted, false, "a non-regular control entry is ignored");
        const obstructed = request(key);
        assert.equal(obstructed.status, 1);
        assert.match(obstructed.stderr, /non-regular entry obstructs cancellation/u);
        rmdirSync(controlPath);
        writeFileSync(controlPath, "x".repeat(4096));
        t.mock.timers.tick(250);
        assert.equal(existsSync(controlPath), false);
        assert.equal(controller.signal.aborted, false, "an oversized control entry is discarded");
        writeFileSync(controlPath, JSON.stringify({ mac: publicDigest }));
        t.mock.timers.tick(250);
        assert.equal(controller.signal.aborted, false, "an artifact writer cannot authorize cancellation");
        if (useStall) {
          const early = request(key, "--stalled");
          assert.equal(early.status, 1);
          assert.match(early.stderr, /no current stalled command/u);
          t.mock.timers.tick(1000);
          clock = 6000;
          t.mock.timers.tick(5000);
          writeFileSync(tree.path("request-progress"), "progress");
          await waitForFile(tree.path("progress-written"), t.signal);
          const stale = request(key, "--stalled");
          assert.equal(stale.status, 0, stale.stderr);
          t.mock.timers.tick(250);
          assert.equal(controller.signal.aborted, false, "new output invalidates a posted stall request");
          clock = 7000;
          t.mock.timers.tick(1000);
          assert.equal(json(join(runDir, "results.json")).stages[0].stall.state, "resumed");
          clock = 12000;
          t.mock.timers.tick(5000);
        }
        if (useStall && process.platform === "win32") {
          const original = json(join(runDir, "request.json"));
          let firstRequest = true;
          const server = createServer(async (incoming, response) => {
            try {
              assert.equal(incoming.method, "POST");
              assert.equal(incoming.url,
                `/api/sessions/owner/test-runs/${original.runId}/private-cancellation`);
              assert.equal(incoming.headers["x-termal-codex-thread"], "owner-thread");
              assert.equal(incoming.headers["x-termal-codex-call"], "owner-stop");
              let body = "";
              for await (const chunk of incoming) body += chunk;
              assert.deepEqual(JSON.parse(body), { action: "stop" });
              if (firstRequest) {
                firstRequest = false;
                const refusal = JSON.stringify({ error: "no unique current stalled command" });
                // Match the host's compression negotiation for JSON refusals.
                if (incoming.headers["accept-encoding"]?.includes("gzip")) {
                  response.writeHead(409, { "content-type": "application/json", "content-encoding": "gzip" });
                  response.end(gzipSync(refusal));
                } else {
                  response.writeHead(409, { "content-type": "application/json",
                    "content-length": Buffer.byteLength(refusal) });
                  response.end(refusal);
                }
                return;
              }
              // The native Rust test covers real custody and signing. This
              // loopback fixture applies that same control-file wire protocol.
              requestRunCancellation(runDir, original, json(join(runDir, "results.json")), key, true);
              response.writeHead(204).end();
            } catch (error) {
              response.writeHead(500).end();
              t.diagnostic(error.message);
            }
          });
          await new Promise((resolve, reject) => {
            server.once("error", reject);
            server.listen(0, "127.0.0.1", resolve);
          });
          try {
            const ownerEnv = { ...env, TERMAL_SESSION_ID: "owner",
              TERMAL_BASE_URL: `http://127.0.0.1:${server.address().port}`,
              CODEX_THREAD_ID: "owner-thread", CODEX_TOOL_CALL_ID: "owner-stop" };
            delete ownerEnv[cancelKeyEnvironment];
            const stop = () => promisify(execFile)(process.execPath,
              [launcher, "cancel", "--stalled", runDir], { cwd: root, env: ownerEnv, windowsHide: true });
            await assert.rejects(stop(), (error) => {
              assert.match(error.stderr, /no unique current stalled command/u);
              return true;
            });
            assert.equal(existsSync(join(runDir, "cancel-request.json")), false);
            const { stdout, stderr } = await stop();
            assert.match(stdout, /Cancellation requested/u);
            assert.equal(stderr, "");
            assert.doesNotMatch(stdout, /CANCEL_KEY/u);
          } finally {
            await new Promise((resolve) => server.close(resolve));
          }
        } else {
          const accepted = request(key, ...(useStall ? ["--stalled"] : []));
          assert.equal(accepted.status, 0, accepted.stderr);
        }
        assert.match(readFileSync(gitSeen, "utf8"), /git/u);
        t.mock.timers.tick(250);
        const result = await running;
        assert.equal(result.cancelled, true);
        assert.equal(result.reason, "cancelled");
        assert.equal(result.stages[0].cleanup.state, "reaped");
        if (useStall) assert.equal(result.stages[1].state, "unrun");
        assert.equal(tree.state("command", pids.command), "gone");
        assert.equal(tree.state("grandchild", pids.grandchild), "gone");
        assert.equal(tree.state("sibling", pids.sibling), "alive");
        const summary = await summarize(runDir);
        assert.match(summary, /^CANCELLED /u);
        assert.doesNotMatch(summary, /INVESTIGATION REQUIRED/u);
        assert.equal(request(key).status, 1);
      } finally {
        t.mock.timers.reset();
        tree.release("command");
        tree.release("grandchild");
        await running;
        await tree.cleanup();
      }
    });
  });

  describe("lifecycle-late", { concurrency: 4 }, () => {
  const execFileAsync = promisify(execFile);
  test("launcher cancel ends an owned detached child tree", async (t) => {
    await lifecycleRepository(t, async (root, sourceEnv) => {
      const env = { ...sourceEnv };
      delete env.NODE_TEST_CONTEXT;
      const tree = processTree(t, root, env);
      const runDir = await createRun({ root, detached: true, stages: [{
        name: "focused", command: process.execPath, args: tree.commandArgs,
      }] }, env);
      const key = randomBytes(32).toString("hex");
      const launcher = fileURLToPath(new URL("./test-launcher.mjs", import.meta.url));
      const worker = await startDetachedRun(runDir, env, key);
      const waitForExit = async () => {
        let timer;
        try {
          return await Promise.race([worker.completion, new Promise((_, reject) => {
            timer = setTimeout(() => reject(new Error("detached fixture did not exit within 15 seconds")), 15000);
          })]);
        } finally {
          clearTimeout(timer);
        }
      };
      try {
        const pids = await tree.ready(worker.completion);
        const posted = await execFileAsync(process.execPath, [launcher, "cancel", runDir], {
          cwd: root, env: { ...env, [cancelKeyEnvironment]: key }, encoding: "utf8", windowsHide: true,
        }).then((out) => ({ status: 0, ...out }), (err) => ({ status: err.code ?? 1, stdout: err.stdout ?? "", stderr: err.stderr ?? "" }));
        assert.equal(posted.status, 0, posted.stderr);
        const exit = await waitForExit();
        assert.equal(exit.code, 1);
        assert.equal(json(join(runDir, "results.json")).cancelled, true);
        assert.equal(tree.state("command", pids.command), "gone");
        assert.equal(tree.state("grandchild", pids.grandchild), "gone");
        assert.equal(tree.state("sibling", pids.sibling), "alive");
      } finally {
        tree.release("command");
        tree.release("grandchild");
        await waitForExit();
        await tree.cleanup();
      }
    });
  });

  test("focused lifecycle: normal success preserves native counts and executes once", async (t) => {
    await lifecycleRepository(t, async (root, env) => {
      const counter = join(root, ".git", "lifecycle-count");
      const runDir = await createRun({ root, stages: [stage("focused", [
        `require('node:fs').appendFileSync(${JSON.stringify(counter)}, 'executed\\n');`,
        "console.log('test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out');",
      ].join("\n"))] }, env);
      const result = await executeRun(runDir, env);
      assert.equal(result.state, "passed");
      assert.equal(result.stages[0].tests.passed, 1);
      assert.equal(readFileSync(counter, "utf8"), "executed\n");
    });
  });

  test("focused lifecycle: successful root exit reaps a still-live descendant and preserves its unrelated sibling", async (t) => {
    await lifecycleRepository(t, async (root, sourceEnv) => {
      const env = { ...sourceEnv }; delete env.NODE_TEST_CONTEXT;
      const tree = processTree(t, root, env);
      const runDir = await createRun({ root, stages: [{ name: "focused", command: process.execPath, args: tree.commandArgs }] }, env);
      const running = executeRun(runDir, env);
      try {
        const pids = await tree.ready(running);
        tree.release("command"); // The grandchild release barrier stays closed.
        const result = await running;
        assert.equal(result.state, "passed", JSON.stringify(result));
        assert.equal(result.stages[0].cleanup.trigger, "command-exit");
        assert.equal(result.stages[0].cleanup.state, "reaped");
        assert.equal(tree.state("grandchild", pids.grandchild), "gone");
        assert.equal(tree.state("sibling", pids.sibling), "alive");
        t.diagnostic(`normal-exit root=${pids.command}, leaf=${pids.grandchild} gone; sibling=${pids.sibling} survives`);
      } finally { tree.release("command"); tree.release("grandchild"); await running; await tree.cleanup(); }
    });
  });

  test("focused lifecycle: the independent grandchild control actually survives its parent without launcher ownership", async (t) => {
    await lifecycleRepository(t, async (root, sourceEnv) => {
      const env = { ...sourceEnv };
      delete env.NODE_TEST_CONTEXT;
      const tree = processTree(t, root, env);
      const command = spawn(process.execPath, tree.commandArgs, {
        cwd: dirname(root), env, windowsHide: true, stdio: "ignore",
      });
      const commandClosed = new Promise((resolveClose) => command.once("close", resolveClose));
      try {
        const pids = await tree.ready();
        assert.equal(pids.command, command.pid);
        tree.release("command");
        await commandClosed;
        assert.equal(tree.state("grandchild", pids.grandchild), "alive",
          "the fixture must expose a surviving descendant when no launcher owns its tree");
        assert.equal(tree.state("sibling", pids.sibling), "alive");
        t.diagnostic(`control parent=${pids.command} exited; independent grandchild=${pids.grandchild} still alive; sibling=${pids.sibling}`);
      } finally {
        tree.release("command");
        tree.release("grandchild");
        await commandClosed;
        await tree.cleanup();
      }
    });
  });

  for (const termination of process.platform === "win32" ? ["SIGTERM", "SIGKILL"] : ["SIGINT", "SIGTERM", "SIGKILL"]) {
    test(`focused lifecycle: ${termination} of the real launcher still reaps descendants and leaves a recovery ledger`, async (t) => {
      await lifecycleRepository(t, async (root, sourceEnv) => {
        const env = { ...sourceEnv };
        delete env.NODE_TEST_CONTEXT;
        const tree = processTree(t, root, env);
        const runDir = await createRun({ root, stages: [{
          name: "focused", command: process.execPath, args: tree.commandArgs,
        }] }, env);
        const launcher = fileURLToPath(new URL("./test-launcher.mjs", import.meta.url));
        const worker = spawn(process.execPath, [launcher, "_run", runDir], {
          cwd: root, env, windowsHide: true, stdio: ["ignore", "pipe", "pipe", "ipc"],
        });
        worker.on("message", (message) => {
          if (message?.type === "CANCELLATION_KEY_REQUEST") {
            worker.send({ type: "CANCELLATION_KEY", key: randomBytes(32).toString("hex") });
          }
          if (message?.type === "READY" && worker.connected) worker.disconnect();
        });
        let output = "";
        worker.stdout.on("data", (chunk) => { output = (output + chunk).slice(-8192); });
        worker.stderr.on("data", (chunk) => { output = (output + chunk).slice(-8192); });
        // Node may omit child close after parent disconnect: https://github.com/nodejs/node/issues/65646
        const exited = new Promise((resolveExit) => worker.once("exit", (code, signal) => resolveExit({ code, signal })));
        const stdioClosed = [worker.stdout, worker.stderr].map((stream) =>
          new Promise((resolveClose) => stream.once("close", resolveClose)));
        const closed = Promise.all([exited, ...stdioClosed]).then(([{ code, signal }]) => ({ code, signal, output }));
        try {
          const pids = await tree.ready(closed);
          const owner = json(join(runDir, "results.json")).stages[0].processOwner;
          assert.ok(owner.pid > 0 && owner.pid !== pids.command);
          // Capture this exact Windows PowerShell bootstrap's unique -CompilerScratch
          // path while it is guaranteed alive holding the command job, so PID reuse
          // by another concurrent launcher owner cannot collide on the script name.
          let bootstrapMarker;
          if (Number.isSafeInteger(owner.bootstrapPid) && owner.bootstrapPid > 0) {
            const bootstrapProbe = processCommandLine(owner.bootstrapPid);
            assert.equal(bootstrapProbe.kind, "command",
              `unable to inspect live bootstrap pid ${owner.bootstrapPid}: ${bootstrapProbe.kind}`);
            const scratchMatch = bootstrapProbe.value.match(/-CompilerScratch\s+(?:"([^"]+)"|(\S+))/u);
            assert.ok(scratchMatch,
              `missing unique -CompilerScratch argument on bootstrap pid ${owner.bootstrapPid}`);
            bootstrapMarker = scratchMatch[1] ?? scratchMatch[2];
          }
          worker.kill(termination); // Only the exact fixture ChildProcess handle.
          await closed;
          const ledger = JSON.parse(await waitForFile(owner.ledger, t.signal));
          // The ledger is published after native job/group cleanup, not after
          // merely asking a reusable PID to stop.
          assert.equal(ledger.nonce, owner.nonce);
          assert.equal(ledger.cleanup.state, "reaped", JSON.stringify(ledger));
          assert.equal(tree.state("command", pids.command), "gone");
          assert.equal(tree.state("grandchild", pids.grandchild), "gone");
          assert.equal(tree.state("sibling", pids.sibling), "alive");
          const guardianMarker = (pid) => (
            pid === owner.bootstrapPid ? bootstrapMarker : basename(runDir)
          );
          for (const guardianPid of [owner.pid, owner.bootstrapPid].filter(
            (pid) => Number.isSafeInteger(pid) && pid > 0,
          )) {
            while (true) {
              const guardianState = witnessState(guardianPid, guardianMarker(guardianPid));
              assert.notEqual(guardianState, "unknown", `unable to inspect process owner pid ${guardianPid}`);
              if (guardianState === "gone") break;
              t.signal.throwIfAborted();
              await tick();
            }
          }
          const current = json(join(runDir, "results.json"));
          assert.notEqual(current.state, "passed");
          if (termination !== "SIGKILL" && process.platform !== "win32") {
            assert.equal(current.interrupted, true, "native signal must pass through the launcher's abort handler");
          }
          if (!current.ended) {
            await recoverRun(runDir, env, {
              isAlive: (pid) => witnessState(pid, guardianMarker(pid)) !== "gone",
            });
            const recovered = json(join(runDir, "results.json"));
            assert.equal(recovered.state, "failed");
            assert.equal(recovered.interrupted, true);
            assert.equal(recovered.stages[0].cleanup.state, "reaped");
            assert.match(await summarize(runDir), /cleanup=reaped.*scope=(best-effort job snapshot before termination|command root only)/u);
          }
          t.diagnostic(`${termination}: launcher=${worker.pid}, command=${pids.command}, leaf=${pids.grandchild}, owner=${owner.pid} gone; sibling=${pids.sibling} unaffected`);
        } finally {
          tree.release("command"); tree.release("grandchild");
          if (worker.exitCode === null && worker.signalCode === null) worker.kill();
          await closed;
          await tree.cleanup();
        }
      });
    });
  }

  test("focused lifecycle: cancellation before launch never starts a command", async (t) => {
    await lifecycleRepository(t, async (root, env) => {
      const marker = join(root, ".git", "must-not-start");
      const runDir = await createRun({ root, stages: [stage("focused",
        `require('node:fs').writeFileSync(${JSON.stringify(marker)}, 'started');`)] }, env);
      const controller = new AbortController(); controller.abort("fixture timeout");
      const result = await executeRun(runDir, env, { signal: controller.signal });
      assert.equal(result.state, "failed");
      assert.equal(result.stages[0].interrupted, true);
      assert.equal(existsSync(marker), false);
    });
  });

  if (process.platform === "win32") {
    test("focused lifecycle: cancellation during Windows owner bootstrap refuses command admission", async (t) => {
      await lifecycleRepository(t, async (root, env) => {
        const marker = join(root, ".git", "bootstrap-must-not-start");
        const controller = new AbortController();
        const outcome = await runOwnedCommand(process.execPath, ["-e",
          `require('node:fs').writeFileSync(${JSON.stringify(marker)}, 'started');`], {
          cwd: root, env, log: join(root, ".git", "bootstrap-cancel.log"), signal: controller.signal,
          // Environment admission is blocked until this callback returns;
          // this is a barrier, not an assumption about compiler speed.
          onOwner: () => controller.abort("buffered bootstrap interrupt"),
        });
        assert.equal(outcome.interrupted, true);
        assert.equal(outcome.code, 1);
        assert.equal(outcome.pid, null, "native command must not have been created");
        assert.equal(existsSync(outcome.ownerLedger), false, "an unadmitted native owner cannot publish a ledger");
        assert.equal(outcome.cleanup.state, "reaped", JSON.stringify(outcome));
        assert.equal(existsSync(marker), false);
        t.diagnostic(`bootstrap-cancel owner=${outcome.ownerPid} exited; no command admitted`);
      });
    });
  }

  test("focused lifecycle: ownership preserves argv and caller environment", async (t) => {
    await lifecycleRepository(t, async (root, sourceEnv) => {
      const record = join(root, ".git", "owner-parity.json");
      const values = ["", "space and quote\"", "trailing\\", "zażółć", "$() & literal"];
      const env = { ...sourceEnv, TERMAL_OWNER_FIXTURE_VALUE: "literal ć & value" };
      const code = `require('node:fs').writeFileSync(${JSON.stringify(record)}, JSON.stringify({ args: process.argv.slice(1), value: process.env.TERMAL_OWNER_FIXTURE_VALUE, modules: process.env.PSModulePath ?? null }));`;
      const runDir = await createRun({ root, stages: [{ name: "focused", command: process.execPath,
        args: ["-e", code, "--", ...values] }] }, env);
      const result = await executeRun(runDir, env);
      assert.equal(result.state, "passed", JSON.stringify(result));
      assert.deepEqual(json(record), { args: values, value: env.TERMAL_OWNER_FIXTURE_VALUE, modules: env.PSModulePath ?? null });
      if (process.platform === "win32") {
        // Compare against Node's real native environment selection, including
        // both insertion orders of case-insensitive duplicate key spellings.
        const read = "process.stdout.write(JSON.stringify({value:process.env.TERMAL_OWNER_DUP, target:process.env.CARGO_TARGET_DIR}))";
        for (const duplicates of [
          { termal_owner_dup: "lower", TERMAL_OWNER_DUP: "upper", cargo_target_dir: "lower-target", CARGO_TARGET_DIR: "upper-target" },
          { TERMAL_OWNER_DUP: "upper", termal_owner_dup: "lower", CARGO_TARGET_DIR: "upper-target", cargo_target_dir: "lower-target" },
        ]) {
          const duplicateEnv = { ...env, ...duplicates };
          const native = await execFileAsync(process.execPath, ["-e", read], {
            cwd: root, env: duplicateEnv, encoding: "utf8", windowsHide: true,
          }).then((out) => ({ status: 0, ...out }), (err) => ({ status: err.code ?? 1, stdout: err.stdout ?? "", stderr: err.stderr ?? "" }));
          assert.equal(native.status, 0, native.stderr);
          const run = await createRun({ root, stages: [{ name: "focused", command: process.execPath, args: ["-e", read] }] }, duplicateEnv);
          const outcome = await executeRun(run, duplicateEnv);
          assert.equal(outcome.state, "passed", JSON.stringify(outcome));
          assert.deepEqual(JSON.parse(readFileSync(join(run, "focused.log"), "utf8")), JSON.parse(native.stdout));
        }
      }
    });
  });

  test("focused lifecycle: a stall notice has its own key and does not consume completion or restart anything", async (t) => {
    await lifecycleRepository(t, async (root, env) => {
      const runDir = await createRun({ root, stages: [stage("focused")], notifyTo: "fixture-parent" }, env);
      const before = readFileSync(join(runDir, "results.json"), "utf8");
      const calls = [];
      const observation = { runId: json(join(runDir, "request.json")).runId,
        stage: "focused", pid: 12345, log: join(runDir, "focused.log"), inactiveMs: 300000, episode: 1 };
      await notifyStall(runDir, observation, env, async (command, args, options) => {
        calls.push({ command, args, options }); return { code: 0, signal: null };
      });
      assert.equal(calls.length, 1);
      assert.equal(calls[0].args[calls[0].args.indexOf("--idempotency-key") + 1], `termal-tests:${observation.runId}:stall-focused-1`);
      assert.equal(readFileSync(join(runDir, "results.json"), "utf8"), before);
      assert.equal(existsSync(join(runDir, "notification.json")), false);
      assert.match(readFileSync(join(runDir, "stall-focused-1.message.txt"), "utf8"), /pid=12345/u);
    });
  });
  });
}
