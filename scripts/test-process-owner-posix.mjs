// Separate from the launcher: IPC closure survives a SIGKILL of its parent.
import { spawn } from "node:child_process";
import { openSync, closeSync, fsyncSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";

// Inject only OS observations/transport for deterministic failure-path tests.
// Production always uses the real group signal, child and private parent IPC.
export function startPosixOwner(request, {
  parent = process, spawnCommand = spawn,
  killGroup = (pid) => process.kill(-pid, "SIGKILL"),
  groupAlive = (pid) => {
    try { process.kill(-pid, 0); return true; }
    catch (error) { if (error.code === "ESRCH") return false; throw error; }
  },
  now = () => performance.now(), sleep = () => new Promise((done) => setTimeout(done, 10)),
  openLog = () => openSync(request.log, "a"), closeLog = closeSync,
  persist = (result) => {
    const partial = `${request.ledger}.partial`;
    const fd = openSync(partial, "wx");
    try { writeFileSync(fd, JSON.stringify(result)); fsyncSync(fd); }
    finally { closeSync(fd); }
    renameSync(partial, request.ledger);
  },
} = {}) {
  const fd = openLog();
  let child, ending;
  let rootOutcome = { code: 1, signal: null };
  const send = (message) => new Promise((done) => {
    if (!parent.connected) { done(new Error("launcher-exit")); return; }
    try { parent.send(message, (error) => done(error)); }
    catch (error) { done(error); }
  });
  const interrupt = (trigger) => finish(trigger, true);
  async function finish(trigger, interrupted = false) {
    if (ending) return ending;
    // The first observation decides the outcome. An interruption can still
    // learn the native exit signal while reaping the child it stopped.
    const observedOutcome = interrupted ? undefined : rootOutcome;
    ending = (async () => {
      let cleanup = "reaped", error;
      try {
        if (child?.pid) {
          let signalError, probeError;
          try { killGroup(child.pid); }
          catch (failure) {
            if (!["ESRCH", "EPERM"].includes(failure.code)) throw failure;
            signalError = failure.code;
          }
          const started = now();
          for (;;) {
            // Darwin may report EPERM while killed members are still zombies.
            // Neither a signal result nor EPERM proves absence. Yield so Node
            // can reap its child, then require a real ESRCH group probe. Send
            // no further signal: a reused group must never be killed here.
            try {
              if (!groupAlive(child.pid)) break;
              probeError = undefined;
            } catch (failure) {
              if (failure.code !== "EPERM") throw failure;
              probeError = failure.code;
            }
            if (now() - started >= request.cleanupBudgetMs) {
              cleanup = "unresolved";
              error = `owned process group did not exit within cleanup budget (signal=${signalError ?? "ok"}, probe=${probeError ?? "present"})`;
              break;
            }
            await sleep();
          }
        }
      } catch (failure) { cleanup = "unresolved"; error = failure.message; }
      const result = {
        ...(observedOutcome ?? rootOutcome), nonce: request.nonce, pid: child?.pid ?? null,
        interrupted,
        cleanup: { state: cleanup, trigger, pids: child?.pid ? [child.pid] : [],
          pidScope: "command root only", ownership: "posix-process-group" },
        ...(error ? { error } : {}),
      };
      if (interrupted || error) result.code = 1;
      try {
        persist(result);
        await send({ type: "finished", nonce: request.nonce, result });
      } finally {
        // A live/uninterruptible root must not keep this observer alive after
        // the budget. The durable result stays unresolved, never reaped/PASS.
        child?.unref();
        closeLog(fd);
        if (parent.connected) parent.disconnect();
      }
      return result;
    })();
    return ending;
  }
  const isValidEnvMap = (value) => {
    if (!value || typeof value !== "object" || Array.isArray(value)) return false;
    const proto = Object.getPrototypeOf(value);
    if (proto !== Object.prototype && proto !== null) return false;
    return Object.entries(value).every(([key, entry]) =>
      typeof key === "string" &&
      key.length > 0 &&
      !key.includes("=") &&
      !key.includes("\0") &&
      typeof entry === "string" &&
      !entry.includes("\0"),
    );
  };
  const spawnChild = (childEnv) => {
    try {
      child = spawnCommand(request.command, request.args, {
        cwd: request.cwd, env: childEnv, detached: true, stdio: ["ignore", fd, fd],
      });
    } catch (error) {
      // Never persist raw spawn validation messages that may echo env values.
      const code = typeof error?.code === "string" ? error.code : "spawn-error";
      rootOutcome = { ...rootOutcome, error: `process owner failed to spawn command (${code})` };
      void finish("spawn-failure");
      return;
    }
    child.once("spawn", () => {
      void send({ type: "started", nonce: request.nonce, pid: child.pid, ownerPid: parent.pid })
        .then((error) => { if (error) return interrupt("launcher-exit"); });
    });
    child.once("error", (error) => { rootOutcome = { ...rootOutcome, error: error.message }; void finish("spawn-failure"); });
    child.once("exit", (code, signal) => { rootOutcome = { code, signal }; void finish("command-exit"); });
  };
  parent.on("message", (message) => {
    if (message?.type === "interrupt") {
      void interrupt(message.reason ?? "interrupt");
      return;
    }
    if (message?.type === "env") {
      if (!request.awaitEnv || child || ending) return;
      if (message.nonce !== request.nonce || !isValidEnvMap(message.env)) {
        rootOutcome = { code: 1, signal: null, error: "invalid process owner environment" };
        void finish("invalid-env");
        return;
      }
      spawnChild(message.env);
    }
  });
  parent.on("disconnect", () => { void interrupt("launcher-exit"); });
  // IPC can fail before its disconnect event. Both paths own the same cleanup.
  parent.on("error", () => { void interrupt("launcher-exit"); });
  if (!parent.connected) { void interrupt("launcher-exit"); return { finish }; }
  if (request.awaitEnv) {
    void send({ type: "ready", nonce: request.nonce })
      .then((error) => { if (error) return interrupt("launcher-exit"); });
  } else {
    spawnChild(parent.env);
  }
  return { finish };
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  startPosixOwner(JSON.parse(readFileSync(process.argv[2], "utf8")));
}
