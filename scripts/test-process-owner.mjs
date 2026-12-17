// Owns one focused command's lifetime; it never enumerates or kills by name.
import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { openSync, closeSync, readFileSync, writeFileSync, appendFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const directory = dirname(fileURLToPath(import.meta.url));
export const PROCESS_CLEANUP_BUDGET_MS = 5000;
export const OWNER_RESPONSE_CHARACTER_LIMIT = 262144;
export const OWNER_STDERR_CHARACTER_LIMIT = 2400;
const PEER_CLOSED_IPC_CODES = new Set(["EPIPE", "ECONNRESET", "ERR_IPC_CHANNEL_CLOSED"]);
const isRecord = (value) => Boolean(value) && typeof value === "object" && !Array.isArray(value);
const isPeerClosedIpcError = (error) =>
  Boolean(error && typeof error.code === "string" && PEER_CLOSED_IPC_CODES.has(error.code));
const isPositiveInt = (value) => Number.isSafeInteger(value) && value > 0;
const isOptionalString = (value) => value === undefined || typeof value === "string";
const isOptionalNullableString = (value) =>
  value === undefined || value === null || typeof value === "string";
const isOptionalNullableNonEmptyString = (value) =>
  value === undefined || value === null || (typeof value === "string" && value.length > 0);
const isValidTerminalResult = (value, expectedNonce) =>
  isRecord(value) &&
  value.nonce === expectedNonce &&
  (value.code === null || Number.isSafeInteger(value.code)) &&
  isOptionalNullableNonEmptyString(value.signal) &&
  (value.pid === undefined || value.pid === null || isPositiveInt(value.pid)) &&
  typeof value.interrupted === "boolean" &&
  isOptionalString(value.error) &&
  isRecord(value.cleanup) &&
  ["reaped", "unresolved"].includes(value.cleanup.state) &&
  typeof value.cleanup.trigger === "string" &&
  Array.isArray(value.cleanup.pids) &&
  value.cleanup.pids.every(isPositiveInt) &&
  isOptionalString(value.cleanup.pidScope) &&
  isOptionalNullableString(value.cleanup.pidObservationError) &&
  isOptionalString(value.cleanup.ownership) &&
  (value.code !== 0 || (
    isPositiveInt(value.pid) &&
    value.error === undefined &&
    value.cleanup.state === "reaped" &&
    !value.interrupted &&
    (value.signal === undefined || value.signal === null) &&
    value.cleanup.trigger === "command-exit"
  ));
// Recovery can see the request before the launcher has recorded onOwner.
// Only the final ledger for this exact command proves group cleanup.
export function recoveredPosixCleanup(log, entry) {
  const read = (suffix) => JSON.parse(readFileSync(log + suffix, "utf8"));
  const request = read(".owner-request.json");
  const owner = entry.processOwner;
  if (entry.log !== log || request.log !== log || request.ledger !== log + ".owner-result.json" ||
      typeof request.nonce !== "string" || !request.nonce ||
      typeof request.command !== "string" || !request.command ||
      !Array.isArray(request.args) || !request.args.every((arg) => typeof arg === "string") ||
      JSON.stringify([request.command, ...request.args]) !== JSON.stringify(entry.command) ||
      typeof request.cwd !== "string" || !request.cwd || request.cwd !== entry.cwd ||
      (owner !== undefined && (!isPositiveInt(owner?.pid) ||
        owner.nonce !== request.nonce || owner.ledger !== request.ledger ||
        (owner.bootstrapPid !== undefined && !isPositiveInt(owner.bootstrapPid))))) {
    throw new Error("process owner request does not match the recorded command");
  }
  const result = read(".owner-result.json");
  if (!isValidTerminalResult(result, request.nonce) ||
      result.cleanup.ownership !== "posix-process-group" || result.cleanup.state !== "reaped" ||
      !result.cleanup.trigger || (entry.pid !== undefined && entry.pid !== result.pid) ||
      (result.pid === null
        ? result.cleanup.pids.length !== 0 || result.cleanup.trigger === "command-exit" ||
          !(result.interrupted || result.cleanup.trigger === "spawn-failure" || result.cleanup.trigger === "invalid-env")
        : !isPositiveInt(result.pid) || result.cleanup.pids.length !== 1 || result.cleanup.pids[0] !== result.pid)) {
    throw new Error("missing or inconsistent confirmation of POSIX process group cleanup");
  }
  return result.cleanup;
}

const isPrematureCommandCompletion = (value, environmentSent) =>
  !environmentSent && (value.code === 0 || value.cleanup.trigger === "command-exit");
const projectTerminalResult = (value) => ({
  nonce: value.nonce,
  code: value.code,
  ...(value.signal !== undefined ? { signal: value.signal } : {}),
  ...(value.pid !== undefined ? { pid: value.pid } : {}),
  interrupted: value.interrupted,
  cleanup: {
    state: value.cleanup.state,
    trigger: value.cleanup.trigger,
    pids: [...value.cleanup.pids],
    ...(value.cleanup.pidScope !== undefined ? { pidScope: value.cleanup.pidScope } : {}),
    ...(value.cleanup.pidObservationError !== undefined
      ? { pidObservationError: value.cleanup.pidObservationError }
      : {}),
    ...(value.cleanup.ownership !== undefined ? { ownership: value.cleanup.ownership } : {}),
  },
  ...(typeof value.error === "string" ? { error: value.error } : {}),
});
const interruptReason = (signal) => `interrupt: ${String(signal.reason ?? "requested").slice(0, 512)}`;
const sanitizePosixOwnerEnv = (sourceEnv) => {
  const compileCache = sourceEnv?.NODE_COMPILE_CACHE;
  if (typeof compileCache !== "string" || compileCache === "" || compileCache.startsWith("/")) {
    return sourceEnv;
  }
  const sanitized = { ...sourceEnv };
  delete sanitized.NODE_COMPILE_CACHE;
  return sanitized;
};

export class OwnerCleanupPending extends Error {
  constructor(pid, detail) {
    super(`native process owner pid ${pid} has no confirmed cleanup ledger: ${detail}. Use recover after the owner exits.`);
  }
}

export async function runOwnedCommand(command, args, { cwd, env, ownerEnv, log, signal, onStart, onOwner, dartBatch }, {
  spawnOwner = spawn, platform = process.platform,
} = {}) {
  if ([command, ...args].some((value) => value.includes("\0"))) {
    throw new Error("owned command and arguments must not contain NUL");
  }
  const windows = platform === "win32";
  const effectiveEnv = !windows && env === undefined ? process.env : env;
  const posixOwnerEnv = windows ? undefined : sanitizePosixOwnerEnv(ownerEnv ?? effectiveEnv);
  const awaitEnv = !windows && posixOwnerEnv !== effectiveEnv;
  const stageEnvSnapshot = awaitEnv && isRecord(effectiveEnv) ? { ...effectiveEnv } : effectiveEnv;
  const fd = openSync(log, "wx");
  closeSync(fd);
  const nonce = randomUUID();
  const requestPath = `${log}.owner-request.json`;
  const ledger = `${log}.owner-result.json`;
  const bootstrap = `${requestPath}.bootstrap.jsonl`;
  writeFileSync(bootstrap, `${JSON.stringify({ phase: "launcher-owner-request", pid: process.pid })}\n`, { flag: "wx" });
  writeFileSync(requestPath, JSON.stringify({
    command, args, cwd, log, ledger, nonce, cleanupBudgetMs: PROCESS_CLEANUP_BUDGET_MS,
    ...(dartBatch ? { dartBatch: true } : {}),
    ...(awaitEnv ? { awaitEnv: true } : {}),
  }), { flag: "wx" });
  if (signal?.aborted) return {
    code: 1, signal: null, interrupted: true,
    cleanup: { state: "reaped", trigger: interruptReason(signal), pids: [] },
  };
  return new Promise((resolve, reject) => {
    const program = process.execPath;
    const ownerArgs = windows
      ? [join(directory, "test-process-owner-windows.mjs"), requestPath]
      : [join(directory, "test-process-owner-posix.mjs"), requestPath];
    appendFileSync(bootstrap, `${JSON.stringify({ phase: "owner-spawn", program, args: ownerArgs, cwd, detached: true })}\n`);
    const owner = spawnOwner(program, ownerArgs, {
      // In particular, skip libuv's Windows parent-private job: this owner
      // must survive launcher death long enough to write its cleanup ledger.
      cwd, env: windows ? env : posixOwnerEnv, detached: true, windowsHide: true,
      stdio: windows ? ["pipe", "pipe", "pipe"] : ["ignore", "ignore", "pipe", "ipc"],
    });
    let result, protocolError, stopControlError, stderr = "", buffer = "", interrupted, bootstrapPid;
    let environmentSent = !windows && !awaitEnv, readyReceived = false, pendingStop;
    let finishedReceived = false, finishedInvalid = false, finishedText;
    const disconnectOwner = () => {
      try {
        if (owner.connected && typeof owner.disconnect === "function") owner.disconnect();
      } catch {
        // Closing an already-broken IPC channel is best effort.
      }
    };
    const requestStop = (reason) => {
      pendingStop ??= reason;
      try {
        if (windows) {
          if (!owner.stdin.destroyed && !owner.stdin.writableEnded) {
            owner.stdin.end(environmentSent ? `${reason}\n` : undefined);
          }
        } else if (owner.connected && (!finishedReceived || finishedInvalid || Boolean(protocolError))) {
          owner.send({ type: "interrupt", reason }, (error) => {
            if (error) {
              stopControlError ??= `owner control failed: ${error.message}`;
              // Let peer-closed IPC errors drain any buffered `finished` frame
              // to EOF; only disconnect locally when a live channel fails writes.
              if (!isPeerClosedIpcError(error)) disconnectOwner();
            }
          });
        }
      } catch (error) {
        if (windows) protocolError ??= `owner control failed: ${error.message}`;
        else {
          stopControlError ??= `owner control failed: ${error.message}`;
          if (!isPeerClosedIpcError(error)) disconnectOwner();
        }
      }
    };
    if (windows) {
      // Keep credentials/environment off disk and out of control output.
      // PowerShell startup may alter its own environment; the command gets
      // exactly the caller's environment instead of that altered copy.
      owner.stdout.setEncoding("utf8");
    }
    owner.stderr.setEncoding("utf8");
    const abort = () => {
      interrupted ??= interruptReason(signal);
      requestStop(interrupted);
    };
    owner.stdin?.on("error", () => {}); // A closed owner is judged from its ledger/close event.
    const receive = (message) => {
      if (message?.type === "finished") {
        finishedReceived = true;
        if (
          message.nonce !== nonce ||
          finishedInvalid ||
          result !== undefined ||
          !isValidTerminalResult(message.result, nonce)
        ) {
          finishedInvalid = true;
          result = undefined;
          finishedText = undefined;
          protocolError ??= message.nonce !== nonce
            ? "process owner nonce mismatch"
            : "invalid process owner finished result";
          requestStop("interrupt: invalid owner response");
          return;
        }
        if (isPrematureCommandCompletion(message.result, environmentSent)) {
          finishedInvalid = true;
          result = undefined;
          finishedText = undefined;
          protocolError ??= "process owner completed before environment delivery";
          requestStop("interrupt: invalid owner response");
          return;
        }
        finishedText = JSON.stringify(message.result);
        result = projectTerminalResult(message.result);
        return;
      }
      if (message?.nonce !== nonce) {
        protocolError ??= "process owner nonce mismatch";
        requestStop("interrupt: invalid owner response");
        return;
      }
      if (message.type === "ready") {
        if (windows || !awaitEnv || readyReceived || finishedReceived) {
          protocolError ??= "unexpected process owner readiness";
          requestStop("interrupt: invalid owner response");
          return;
        }
        readyReceived = true;
        if (pendingStop || signal?.aborted) {
          requestStop(pendingStop ?? interruptReason(signal));
          return;
        }
        // Keep stage environment off disk while letting the POSIX Node wrapper
        // run under its own POSIX env before handing the child its exact env.
        environmentSent = true;
        try {
          owner.send({ type: "env", nonce, env: stageEnvSnapshot }, (error) => {
            if (error) {
              protocolError ??= `owner environment delivery failed: ${error.message}`;
              requestStop("interrupt: owner env failed");
            }
          });
        } catch (error) {
          protocolError ??= `owner environment delivery failed: ${error.message}`;
          requestStop("interrupt: owner env failed");
        }
      } else if (message.type === "started") {
        if (finishedReceived) {
          protocolError ??= "process owner started after finished";
          requestStop("interrupt: invalid owner response");
          return;
        }
        if (awaitEnv && !environmentSent) {
          protocolError ??= "process owner started before environment delivery";
          requestStop("interrupt: invalid owner response");
          return;
        }
        // POSIX IPC can drop a signal sent before the owner's ESM listener
        // exists. This acknowledgement proves that listener is now installed.
        if (pendingStop) requestStop(pendingStop);
        try { onStart?.(message.pid); }
        catch (error) {
          protocolError ??= error.message;
          requestStop("interrupt: observation failed");
        }
      } else if (message.type === "bootstrap") {
        if (finishedReceived) {
          protocolError ??= "process owner bootstrapped after finished";
          requestStop("interrupt: invalid owner response");
          return;
        }
        if (!windows || !Number.isSafeInteger(message.pid) || message.pid <= 0) {
          protocolError ??= "invalid native process owner identity";
          requestStop("interrupt: invalid native owner identity");
          return;
        }
        bootstrapPid = message.pid;
        try { onOwner?.({ pid: owner.pid, ledger, nonce, bootstrapPid }); }
        catch (error) { protocolError ??= error.message; requestStop("interrupt: bootstrap observation failed"); }
        if (!environmentSent && !pendingStop && !signal?.aborted) {
          // The native owner waits for this private environment message.
          // Admit its command only after recovery has its bootstrap PID.
          environmentSent = true;
          owner.stdin.write(`${JSON.stringify(env)}\n`);
        }
      }
    };
    if (windows) owner.stdout.on("data", (chunk) => {
      buffer += chunk;
      if (buffer.length > OWNER_RESPONSE_CHARACTER_LIMIT) { protocolError ??= "process owner response exceeded limit"; requestStop("interrupt: invalid owner response"); return; }
      let newline;
      while ((newline = buffer.indexOf("\n")) >= 0) {
        const line = buffer.slice(0, newline).trim(); buffer = buffer.slice(newline + 1);
        // Bootstrap warnings are diagnostic output, never control messages.
        if (!line.startsWith("TERMAL_OWNER ")) continue;
        try { receive(JSON.parse(line.slice("TERMAL_OWNER ".length))); } catch (error) { protocolError ??= error.message; requestStop("interrupt: invalid owner response"); }
      }
    });
    else owner.on("message", receive);
    owner.stderr.on("data", (chunk) => { stderr = (stderr + chunk).slice(-OWNER_STDERR_CHARACTER_LIMIT); });
    owner.once("error", (error) => { protocolError ??= error.message; });
    owner.once("close", (code, closeSignal) => {
      signal?.removeEventListener("abort", abort);
      const ownerDiagnostics = { code, signal: closeSignal, stderr };
      try { appendFileSync(bootstrap, `${JSON.stringify({ phase: "owner-close", pid: owner.pid, code, signal: closeSignal })}\n`); }
      catch (error) { protocolError ??= `owner trace failed: ${error.message}`; }
      if (code !== 0) protocolError ??= `process owner failed: exit=${code ?? "unknown"} signal=${closeSignal ?? "none"}${stderr ? `; ${stderr}` : ""}`;
      let hasLedger = false;
      if (!windows || environmentSent) {
        try {
          const durable = JSON.parse(readFileSync(ledger, "utf8"));
          if (
            !isValidTerminalResult(durable, nonce) ||
            finishedInvalid ||
            (finishedReceived && JSON.stringify(durable) !== finishedText)
          ) {
            throw new Error("missing or inconsistent process owner result");
          }
          if (isPrematureCommandCompletion(durable, environmentSent)) {
            throw new Error("process owner completed before environment delivery");
          }
          hasLedger = true;
          if (!finishedReceived) {
            protocolError ??= "process owner finished message was lost";
            result = projectTerminalResult(durable);
          }
        } catch (error) {
          if (windows) {
            // Guardian closure does not prove the native job owner has
            // finished. Leave the saved running entry available to recover.
            reject(new OwnerCleanupPending(bootstrapPid, protocolError ?? error.message));
            return;
          }
          protocolError ??= error.message;
        }
      }
      const settledCleanly = code === 0 && hasLedger && finishedReceived && !finishedInvalid && !protocolError;
      if (stopControlError && !settledCleanly) {
        protocolError = protocolError ? `${protocolError}; ${stopControlError}` : stopControlError;
      }
      if (!result) protocolError ??= "missing process owner result";
      if (!result) result = { code: 1, signal: closeSignal, cleanup: { state: "unresolved", trigger: "owner-failure", pids: [] } };
      // Defense in depth; every accepted result or fallback already carries a record cleanup.
      if (!isRecord(result.cleanup)) result.cleanup = { state: "unresolved", trigger: "owner-failure", pids: [] };
      // A validated ledger tells us whether the owner acted on the abort.
      // Closing the IPC channel can lag behind a completed command.
      if (signal?.aborted && (result.interrupted || (protocolError && !hasLedger))) {
        result.interrupted = true; result.code = 1;
        result.cleanup = { ...result.cleanup, ownerTrigger: result.cleanup.trigger, trigger: interruptReason(signal) };
      }
      if (protocolError) {
        result.code = windows && hasLedger && result.code ? result.code : 1;
        result.error = protocolError;
        if (!hasLedger) result.cleanup = { ...result.cleanup, state: "unresolved" };
      }
      resolve({ ...result, ownerDiagnostics, ownerPid: owner.pid, bootstrapPid, ownerLedger: ledger });
    });
    try { if (Number.isSafeInteger(owner.pid)) onOwner?.({ pid: owner.pid, ledger, nonce }); }
    catch (error) { protocolError ??= error.message; requestStop("interrupt: owner observation failed"); }
    signal?.addEventListener("abort", abort, { once: true });
    if (signal?.aborted) abort();
  });
}
