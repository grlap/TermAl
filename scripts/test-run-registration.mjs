// Split from the launch boundary in scripts/test-launcher.mjs. Owns the
// bounded host registration handshake, not execution, credit or restart policy.
import { createHash, randomUUID } from "node:crypto";
import { realpathSync } from "node:fs";
import { sourceOwnerPinValid } from "./test-launcher-input.mjs";
import { engramOperationBudgetMs, sourceMetadataBudgetMs, sourceMetadataHttpBudgetMs, warnSlowEngramOperation } from "./source-id-budget.mjs";

const contextVariables = ["TERMAL_BASE_URL", "TERMAL_SESSION_ID", "TERMAL_CLI"];
// A held-claim read admitted near the host's shared deadline keeps its full
// operation window. Fund that overrun as well as admission and reply delivery.
export const registrationBudgetMs = engramOperationBudgetMs * 2 + 3_000;
export const sourceRegistrationBudgetMs = sourceMetadataBudgetMs + registrationBudgetMs;
const responseByteLimit = 65_536;
const contract = "termal-durable-test-run-registration";
const version = 1;
const errorPrefix = "registration error:";
// The host's typed 503 for a project Engram store in repair
// (src/engram/host_adapter/store_transient.rs). Nothing was recorded, so the unchanged
// request is sent again after a printed wait, within this overall bound.
const storeTransientCode = "engram_store_transient";
export const storeTransientWaitMs = 15 * 60_000;
const storeTransientPausesMs = [10_000, 20_000, 40_000];
const storeTransientPauseCapMs = 60_000;
const immutableFields = ["runId", "root", "stages", "notifyTo", "full", "scope", "detached",
  "creatorPid", "owner", "started", "requiredBinaryEnv", "prerequisiteFiles", "needsCargo", "liveEngram"];

function ordered(value) {
  if (Array.isArray(value)) return value.map(ordered);
  if (value && typeof value === "object") {
    return Object.fromEntries(Object.keys(value).sort().map((key) => [key, ordered(value[key])]));
  }
  return value;
}

function requestIdentity(request) {
  const immutable = Object.fromEntries(immutableFields.map((name) => [name, request[name] ?? null]));
  // The input kind decides where the host takes the run's binding from, so
  // it is immutable too. It is hashed only when the request names one: a
  // request without it keeps exactly the identity it always had. This must
  // match the host's test_run_registration_identity.
  if (request.input !== undefined) immutable.input = request.input;
  // Optional executable provenance is immutable too. Omitting it preserves
  // every legacy request's identity; this additive lane starts no owner call.
  if (request.sourceOwner !== undefined) immutable.sourceOwner = request.sourceOwner;
  if (request.requestMessageId !== undefined) {
    immutable.requestMessageId = validateRequestMessageId(request.requestMessageId);
  }
  if (request.typedLaunchStamp !== undefined) {
    immutable.typedLaunchStamp = validateTypedLaunchStamp(request.typedLaunchStamp);
  }
  return createHash("sha256").update(JSON.stringify(ordered(immutable))).digest("hex");
}

export function validateRequestMessageId(value) {
  if (typeof value !== "string" || !/^(?:mailbox-message-[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|relay-message-[A-Za-z0-9_-]{1,1024})$/u.test(value)) {
    throw new Error("registration error: malformed requestMessageId");
  }
  return value;
}

function pathIdentity(path) {
  if (typeof path !== "string" || !path) {
    throw new Error("registration error: missing or malformed registration path");
  }
  let canonical;
  try { canonical = realpathSync.native(path); }
  catch { throw new Error("registration error: registration path is unavailable or inaccessible"); }
  const key = canonical.replace(/^\\\\\?\\/u, "").replaceAll("\\", "/");
  return process.platform === "win32" ? key.toLowerCase() : key;
}

export function hasTermalContext(env) {
  return contextVariables.some((name) => env[name] !== undefined);
}

function hostConfiguration(env) {
  const session = env.TERMAL_SESSION_ID;
  if (typeof session !== "string" || !/^[A-Za-z0-9_-]{1,128}$/u.test(session)) {
    throw new Error("registration error: missing or malformed TERMAL_SESSION_ID");
  }
  let base;
  try { base = new URL(env.TERMAL_BASE_URL); } catch {
    throw new Error("registration error: missing or malformed TERMAL_BASE_URL");
  }
  if (!["http:", "https:"].includes(base.protocol) || base.username || base.password || base.search || base.hash) {
    throw new Error("registration error: unsupported TermAl host URL");
  }
  return { session, base, url: new URL(`/api/sessions/${encodeURIComponent(session)}/test-runs`, base) };
}

export function validateRegistrationContext(env) {
  if (hasTermalContext(env)) hostConfiguration(env);
}

function validateTypedLaunchStamp(value) {
  if (typeof value !== "string" || !/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/u.test(value)) {
    throw new Error("registration error: malformed typed launch stamp; no tests started");
  }
  return value;
}

export async function sourceOwnerMetadata(env = process.env, { launchAdmission = false } = {}) {
  if (!hasTermalContext(env)) return null;
  const { session, base } = hostConfiguration(env);
  const controller = new AbortController();
  const timeout = setTimeout(() => controller.abort(), sourceMetadataHttpBudgetMs);
  const warning = warnSlowEngramOperation("source owner metadata");
  try {
    const url = new URL(`/api/sessions/${encodeURIComponent(session)}/source-owner`, base);
    const headers = {};
    if (launchAdmission) {
      headers["x-termal-launch-admission"] = "1";
      if (env.CODEX_THREAD_ID || env.CODEX_TOOL_CALL_ID) {
        if (!env.CODEX_THREAD_ID || !env.CODEX_TOOL_CALL_ID) {
          throw new Error("source owner metadata lacks the original Codex thread or tool call; no tests started");
        }
        headers["x-termal-codex-thread"] = env.CODEX_THREAD_ID;
        headers["x-termal-codex-call"] = env.CODEX_TOOL_CALL_ID;
      }
    }
    const response = await fetch(url, { signal: controller.signal, redirect: "error", headers });
    if (!response.ok) {
      const refusal = await hostRefusal(response);
      const shown = refusal ? `: ${refusal.reason}${refusal.code ? `; code ${refusal.code}` : ""}` : "";
      const error = new Error(`source owner metadata refused (${response.status}${shown}); no tests started`);
      // Only the host's typed refusal for an unconfigured project has its own
      // remedy; every other refusal keeps the launcher's existing correction.
      error.sourceOwnerUnconfigured = refusal?.code === sourceOwnerUnconfiguredCode;
      throw error;
    }
    const pin = await readResponse(response);
    if (!sourceOwnerPinValid(pin)) throw new Error("source owner metadata is malformed or unsupported; no tests started");
    if (!launchAdmission) return pin;
    const stamp = response.headers.get("x-termal-typed-launch");
    return { pin, ...(stamp === null ? {} : { typedLaunchStamp: validateTypedLaunchStamp(stamp) }) };
  } catch (error) {
    if (error?.message?.startsWith("source owner metadata")) throw error;
    // Metadata admission has its own boundary. Keep transport failures named
    // without copying exception messages, credentials or response bodies.
    throw new Error(`source owner metadata unavailable (${failureCategory(error, controller.signal)}; ${transportCode(error)}); no tests started`,
      { cause: error });
  } finally { clearTimeout(timeout); clearTimeout(warning); }
}

// The most characters of a host's refusal reason a launcher refusal repeats,
// counted after escaping.
const hostReasonChars = 512;
// The host's typed code for a project with no Engram binaryPath configured
// (src/wire/errors.rs).
const sourceOwnerUnconfiguredCode = "engram_source_owner_unconfigured";

// The host's own reason for refusing source-owner metadata, from a bounded
// JSON reply carrying a non-empty `error` string, with its `code` when that is
// a lowercase snake_case identifier. The body must be valid UTF-8. Control,
// format and lone surrogate characters are escaped, as is a backslash so that
// an escape cannot be imitated, and the shown text is cut on a whole escape,
// stating the received length. Any other reply has no reason, and nothing else
// from it is repeated.
async function hostRefusal(response) {
  let body;
  try { body = await readResponse(response, { strictUtf8: true }); } catch { return undefined; }
  if (!body || typeof body !== "object" || typeof body.error !== "string" || !body.error) return undefined;
  const received = [...body.error];
  let shown = "";
  let shownChars = 0;
  for (const character of received) {
    const escaped = character === "\\" ? "\\\\"
      : /[\p{Cc}\p{Cf}\p{Cs}\p{Zl}\p{Zp}]/u.test(character)
        ? `\\u{${character.codePointAt(0).toString(16)}}` : character;
    const width = [...escaped].length;
    if (shownChars + width > hostReasonChars) {
      shown += `… (${received.length} characters)`;
      break;
    }
    shownChars += width;
    shown += escaped;
  }
  const code = typeof body.code === "string" && body.code.length <= 64
    && /^[a-z][a-z0-9]*(?:_[a-z0-9]+)*$/u.test(body.code) ? body.code : undefined;
  return { reason: shown, code };
}

// A refusal's reason is shown to the user, so its body must decode as UTF-8
// without replacement; other host replies keep the lenient decoding.
const strictUtf8 = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });

async function readResponse(response, { strictUtf8: strict = false } = {}) {
  if (!response.body) throw responseFailure("missing_response", "host response has no body");
  let length = 0;
  const chunks = [];
  for await (const chunk of response.body) {
    length += chunk.length;
    if (length > responseByteLimit) throw responseFailure("oversized_response", "oversized host response");
    chunks.push(chunk);
  }
  try {
    const bytes = Buffer.concat(chunks);
    return JSON.parse(strict ? strictUtf8.decode(bytes) : bytes.toString("utf8"));
  } catch { throw responseFailure("malformed_response", "malformed host response"); }
}

function responseFailure(category, message) {
  const error = new Error(`${errorPrefix} ${message}`);
  error.registrationCategory = category;
  return error;
}

function failureCategory(error, signal) {
  if (error?.registrationCategory) return error.registrationCategory;
  return signal?.aborted || error?.name === "AbortError" || error?.name === "TimeoutError"
    ? "aborted" : "transport_failure";
}

function transportErrorCode(error) {
  let cause = error;
  for (let depth = 0; cause && depth < 4; depth += 1, cause = cause.cause) {
    if (typeof cause.code === "string") return cause.code;
  }
}

function transportCode(error) {
  // Never copy exception messages, URLs, stacks or request/response bodies.
  const code = transportErrorCode(error);
  return code === undefined ? "unavailable" : code.replace(/[^A-Za-z0-9_-]/gu, "").slice(0, 80);
}

// Advisory timings only. The original Date.now deadline, exact request bytes,
// ACK predicates and retry decisions remain the execution boundary.
class RegistrationDiagnostics {
  constructor(request, deadline, operation = "registration", budgetMs = registrationBudgetMs) {
    this.started = performance.now();
    this.runId = request.runId;
    this.requestDigest = requestIdentity(request);
    this.ownerSessionId = request.owner;
    this.operationId = randomUUID();
    this.operation = operation;
    this.deadline = deadline;
    this.budgetMs = budgetMs;
    this.phaseStarted = this.started;
    this.phase = "operation_start";
    this.method = "POST";
    this.attempt = 1;
    this.status = "unavailable";
    this.spans = [];
    this.queryAttempt = 0;
    this.transportResets = 0;
  }

  enter(phase, status = this.status) {
    const now = performance.now();
    if (this.spans.length < 16) this.spans.push(`${this.phase}:${(this.phaseStarted - this.started).toFixed(1)}-${(now - this.started).toFixed(1)}`);
    this.phase = phase;
    this.method = phase.startsWith("get_") ? "GET" : "POST";
    this.status = status;
    this.phaseStarted = now;
  }

  fields(category) {
    const now = performance.now();
    return `phase=${this.phase}; category=${category}; runId=${this.runId}; attempt=${this.attempt}; httpStatus=${this.status}; `
      + `operationId=${this.operationId}; operation=${this.operation}; requestDigest=${this.requestDigest}; `
      + `elapsedMs=${(now - this.started).toFixed(1)}; phaseElapsedMs=${(now - this.phaseStarted).toFixed(1)}; `
      + `budgetMs=${this.budgetMs}; deadlineEpochMs=${this.deadline}; remainingMs=${Math.max(0, this.deadline - Date.now())}; `
      + `queryAttempt=${this.queryAttempt}; transportResets=${this.transportResets}; spans=${this.spans.join(",").slice(0, 224)}`;
  }

  failure(error, signal) {
    // A GET error must retain its own phase when crossing the POST catch.
    if (error?.registrationDiagnostic) return error;
    const category = error?.message?.startsWith(errorPrefix) && !error.registrationCategory
      && /_(?:identity|validation|immutable)$/u.test(this.phase)
      ? "identity_mismatch" : failureCategory(error, signal);
    const human = error?.message?.startsWith(errorPrefix)
      ? `${this.method} ${this.phase.endsWith("headers") ? "send" : "response"}: ${error.message.slice(errorPrefix.length).trim()}`
      : `${this.method} ${this.phase.endsWith("headers") ? "send" : "body"} ${category === "aborted" ? "aborted" : `transport failure (${transportCode(error)})`}; no tests started`;
    const result = new Error(`${errorPrefix} ${human}; ${this.fields(category)}`.slice(0, 1280), { cause: error });
    result.registrationDiagnostic = true;
    if (error?.durabilityPending) result.durabilityPending = error.durabilityPending;
    if (error?.storeTransient) result.storeTransient = true;
    const stateLock = boundedStateLockEvidence(error?.stateLock);
    if (stateLock) result.stateLock = stateLock;
    return result;
  }

  success() {
    console.log(`registration diagnostic: ${this.fields("confirmed")}`);
  }
}

// A pending reply is not a definite no-write refusal or an acknowledgement.
// Keep only this POST's validated identity and the supported wire fields;
// arbitrary response fields must not enter the error or retained artifact.
function registrationPending(body, response, diagnostics, reason) {
  if (response.status !== 503 || diagnostics.method !== "POST" || diagnostics.phase !== "post_body"
      || body?.contract !== "termal-durability-pending" || body.version !== 1
      || body.code !== "durability_pending" || body.outcome !== "pending"
      || body.operation !== "test_run_registration" || body.retry?.mode !== "same_request"
      || typeof body.error !== "string" || !body.error.trim()
      || typeof body.identity?.runId !== "string" || !body.identity.runId
      || body.identity?.runId !== diagnostics.runId
      || body.identity?.requestDigest !== diagnostics.requestDigest
      || body.identity?.ownerSessionId !== diagnostics.ownerSessionId) return;
  return {
    error: reason,
    contract: "termal-durability-pending", version: 1, code: "durability_pending", outcome: "pending",
    operation: "test_run_registration",
    identity: { runId: diagnostics.runId, requestDigest: diagnostics.requestDigest,
      ownerSessionId: diagnostics.ownerSessionId },
    retry: { mode: "same_request" },
  };
}

// Advisory only: reject unsupported/malformed evidence without changing the
// pending-envelope validation or any refusal/retry/ACK/deadline decision.
export function boundedStateLockEvidence(value) {
  const uint = (n) => Number.isSafeInteger(n) && n >= 0;
  const id = (n) => typeof n === "string" && /^(?:0|[1-9][0-9]{0,19})$/u.test(n);
  if (!value || value.contract !== "termal-state-lock-observation" || value.version !== 1
      || typeof value.instanceId !== "string" || !/^[A-Za-z0-9_-]{1,64}$/u.test(value.instanceId)
      || !id(value.mutexEpoch) || !uint(value.lossCount) || !uint(value.evictionCount)
      || !uint(value.truncationCount) || typeof value.partial !== "boolean"
      || typeof value.unavailable !== "boolean" || value.note !== "requested wait includes wall scheduling"
      || !Array.isArray(value.waits) || value.waits.length > 8
      || !Array.isArray(value.holders) || value.holders.length > 4) return;
  if ((value.unavailable || value.lossCount || value.evictionCount || value.truncationCount) && !value.partial) return;
  const site = (v) => v && typeof v.file === "string" && v.file.length <= 96
    && /^src\/(?:[A-Za-z0-9_.-]+\/)*[A-Za-z0-9_.-]+\.rs$/u.test(v.file)
    && !v.file.split("/").some((part) => part === "." || part === "..")
    && uint(v.line) && v.line > 0 && uint(v.column) && v.column > 0
    ? { file: v.file, line: v.line, column: v.column } : undefined;
  const waits = [];
  const holders = [];
  for (const row of value.waits) {
    const at = site(row?.site);
    if (!at || !id(row.holdId) || row.holdId === "0" || !uint(row.requestedMicros)
        || !uint(row.acquiredMicros) || row.requestedMicros > row.acquiredMicros) return;
    waits.push({ holdId: row.holdId, site: at,
      requestedMicros: row.requestedMicros, acquiredMicros: row.acquiredMicros });
  }
  for (const row of value.holders) {
    const at = site(row?.site);
    if (!at || !id(row.holdId) || row.holdId === "0" || !uint(row.acquiredMicros)) return;
    const common = { holdId: row.holdId, site: at, acquiredMicros: row.acquiredMicros };
    if (row.state === "released" && uint(row.releasedMicros) && row.releasedMicros >= row.acquiredMicros) {
      holders.push({ ...common, releasedMicros: row.releasedMicros, state: "released" });
    } else if (row.state === "active" && uint(row.ageMicros)) {
      holders.push({ ...common, ageMicros: row.ageMicros, state: "active" });
    } else return;
  }
  const block = { contract: "termal-state-lock-observation", version: 1,
    instanceId: value.instanceId, mutexEpoch: value.mutexEpoch,
    lossCount: value.lossCount, evictionCount: value.evictionCount, truncationCount: value.truncationCount,
    partial: value.partial, unavailable: value.unavailable, note: value.note, waits, holders };
  return Buffer.byteLength(JSON.stringify(block), "utf8") <= 2048 ? block : undefined;
}

async function httpFailure(response, diagnostics, signal) {
  let reason = "host reason unavailable";
  let bodyCategory = "missing_reason";
  let bodyCode = "unavailable";
  let pending;
  let stateLock;
  let storeTransient = false;
  try {
    const body = await readResponse(response);
    if (typeof body?.error === "string" && body.error.trim()) {
      reason = body.error.replace(/[\u0000-\u001f\u007f\u2028\u2029]/gu, " ").slice(0, 384);
      bodyCategory = "host_reason";
    }
    pending = registrationPending(body, response, diagnostics, reason);
    if (pending) stateLock = boundedStateLockEvidence(body.stateLock);
    storeTransient = !pending && response.status === 503 && diagnostics.method === "POST"
      && body?.code === storeTransientCode;
  } catch (error) {
    // Non-2xx forbids execution. Only the fully validated pending envelope
    // permits the bounded same-request replay; a body failure
    // cannot turn that status into an ambiguous retryable POST transport loss.
    bodyCategory = failureCategory(error, signal);
    bodyCode = transportCode(error);
  }
  const disposition = pending ? "registration durability is pending; retry the unchanged original request; no tests started"
    : storeTransient ? `the project's Engram store is in repair (${storeTransientCode}); no tests started`
      : "host refused registration";
  const error = responseFailure(pending ? "durability_pending" : storeTransient ? storeTransientCode : "http_error",
    `${diagnostics.method} HTTP ${response.status}: ${disposition}; ${reason}; errorBodyCategory=${bodyCategory}; errorBodyCode=${bodyCode}`);
  if (pending) error.durabilityPending = pending;
  if (storeTransient) error.storeTransient = true;
  if (stateLock) error.stateLock = stateLock;
  return diagnostics.failure(error, signal);
}

function validateAcknowledgement(acknowledgement, runId) {
  if (!acknowledgement || acknowledgement.contract !== contract || acknowledgement.version !== version
      || acknowledgement.runId !== runId || acknowledgement.registered !== true) {
    const category = !acknowledgement || typeof acknowledgement !== "object" ? "malformed_acknowledgement"
      : acknowledgement.contract !== contract || acknowledgement.version !== version ? "unsupported_contract"
        : acknowledgement.runId !== runId ? "identity_mismatch" : "disposition_mismatch";
    throw responseFailure(category, "host did not acknowledge this exact run with the supported durable contract");
  }
}

// Only these labels may reach the diagnostic, never values from the binding.
function selectedBindingMismatch(binding) {
  if (binding === undefined) return "missing_binding";
  if (binding?.kind !== "selectedLaunch") return "incompatible_kind";
  if (binding.launchStamp !== undefined) return "unexpected_launch_stamp";
  if (typeof binding.executionId !== "string" || !/^observed-[0-9a-f]{64}$/u.test(binding.executionId)) {
    return "invalid_execution_id";
  }
}

function validateCausalBinding(request, binding, { requireSelectedBinding = false, phase } = {}) {
  if (request.typedLaunchStamp !== undefined) {
    if (request.requestMessageId !== undefined
        || binding?.kind !== "typedWake" || binding.launchStamp !== request.typedLaunchStamp
        || typeof binding.executionId !== "string" || !/^observed-[0-9a-f]{64}$/u.test(binding.executionId)) {
      throw responseFailure("identity_mismatch", "host did not acknowledge the original typed launch binding; no tests started");
    }
    return { kind: binding.kind, launchStamp: binding.launchStamp, executionId: binding.executionId };
  }
  if (request.requestMessageId !== undefined) {
    if (binding === undefined && !requireSelectedBinding) return undefined;
    const reason = selectedBindingMismatch(binding);
    if (reason) {
      let detail = "";
      if (requireSelectedBinding && phase === "post_validation") {
        detail = `selectedLaunchReason=${reason}; `;
        if (reason === "missing_binding") detail += "check the active host for compatibility with selectedLaunch; ";
      }
      throw responseFailure("identity_mismatch",
        `host did not acknowledge the original selected launch binding; ${detail}no tests started`);
    }
    return { kind: binding.kind, executionId: binding.executionId };
  }
  if (binding !== undefined) {
    throw responseFailure("identity_mismatch", "host did not acknowledge the original typed launch binding; no tests started");
  }
  return undefined;
}

async function queryRegisteredRun(request, runDirectory, configuration, deadline, diagnostics, causalBinding) {
  diagnostics.enter("get_headers", "unavailable");
  const remaining = deadline - Date.now();
  if (remaining <= 0) throw diagnostics.failure(responseFailure("aborted", "GET query budget exhausted; no tests started"));
  const controller = new AbortController();
  const timeout = setTimeout(() => controller.abort(), remaining);
  try {
    const url = new URL(`/api/test-runs/${encodeURIComponent(request.runId)}`, configuration.base);
    url.searchParams.set("view", "registration");
    const options = {
      signal: controller.signal, redirect: "error",
      headers: { "x-termal-registration-operation": diagnostics.operationId, "x-termal-registration-attempt": String(diagnostics.attempt) },
    };
    let response;
    // This is an idempotent exact read, not a new registration. A reset before
    // fetch delivers a Response permits one reread under the original budget.
    // It does not prove a stale pooled socket or that no wire bytes arrived.
    for (let attempt = 1; attempt <= 2; attempt += 1) {
      diagnostics.queryAttempt = attempt;
      if (attempt > 1) diagnostics.enter("get_headers", "unavailable");
      if (controller.signal.aborted || Date.now() >= deadline) {
        throw responseFailure("aborted", "GET query budget exhausted; no tests started");
      }
      try {
        response = await fetch(url, options);
        break;
      } catch (error) {
        const reset = failureCategory(error, controller.signal) === "transport_failure"
          && transportErrorCode(error) === "ECONNRESET";
        if (reset) diagnostics.transportResets += 1;
        if (attempt !== 1 || !reset || controller.signal.aborted || Date.now() >= deadline) throw error;
        diagnostics.enter("get_reset", "unavailable");
      }
    }
    // Once a Response exists, status, body and identity failures are terminal.
    diagnostics.enter("get_body", response.status);
    if (!response.ok) {
      throw await httpFailure(response, diagnostics, controller.signal);
    }
    const { run } = await readResponse(response);
    diagnostics.enter("get_identity");
    if (!run || run.runId !== request.runId || run.ownerSessionId !== configuration.session
        || run.initiatingSessionId !== configuration.session || run.registrationState !== "registered"
        || run.trackingDurability !== "durable" || !Array.isArray(run.trackingProvenances)
        || !run.trackingProvenances.includes("launcherRegistered")
        || pathIdentity(run.runDir) !== pathIdentity(runDirectory)
        || pathIdentity(run.worktree) !== pathIdentity(request.root)
        || run.creatorPid !== request.creatorPid || run.startedAt !== request.started
        || run.detached !== request.detached || run.requestMessageId !== request.requestMessageId) {
      const category = run?.runId !== request.runId ? "identity_mismatch"
        : run.registrationState !== "registered" ? "disposition_mismatch"
          : run.trackingDurability !== "durable" ? "durability_unconfirmed" : "identity_mismatch";
      throw responseFailure(category, "host query does not confirm this exact durable run");
    }
    const observedBinding = validateCausalBinding(request, run.causalBinding, {
      requireSelectedBinding: causalBinding?.kind === "selectedLaunch",
    });
    if (observedBinding?.kind !== causalBinding?.kind
        || observedBinding?.launchStamp !== causalBinding?.launchStamp
        || observedBinding?.executionId !== causalBinding?.executionId) {
      const label = causalBinding?.kind === "selectedLaunch" || observedBinding?.kind === "selectedLaunch"
        ? "original selected launch execution"
        : "original typed launch execution";
      throw responseFailure("identity_mismatch", `host query does not confirm the ${label}`);
    }
    return run;
  } catch (error) {
    throw diagnostics.failure(error, controller.signal);
  } finally { clearTimeout(timeout); }
}

// `wait` is a test seam: the overall bound and the pause between sends.
export async function registerTestRun(request, runDirectory, env = process.env, {
  boundMs = storeTransientWaitMs,
  pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
} = {}) {
  let waited = 0;
  for (let sends = 0; ; sends += 1) {
    const warning = warnSlowEngramOperation("test run registration");
    try { return await registerTestRunWithin(request, runDirectory, env); }
    catch (error) {
      if (!error?.storeTransient) throw error;
      const next = Math.min(storeTransientPausesMs[sends] ?? storeTransientPauseCapMs, boundMs - waited);
      if (next <= 0) {
        const exhausted = new Error(`${errorPrefix} the project's Engram store stayed in repair (${storeTransientCode}) `
          + `through ${sends + 1} sends and ${Math.round(waited / 1000)} s of pauses, the wait bound; no tests started; `
          + `rerun once the store is ready; last refusal: ${error.message.slice(errorPrefix.length).trim()}`.slice(0, 1280),
        { cause: error });
        exhausted.storeTransient = true;
        throw exhausted;
      }
      console.log(`registration waiting: the project's Engram store is in repair (${storeTransientCode}); `
        + `sending the unchanged request again in ${Math.round(next / 1000)} s `
        + `(paused ${Math.round(waited / 1000)} s of ${Math.round(boundMs / 1000)} s); no tests started yet`);
      await pause(next);
      waited += next;
    } finally { clearTimeout(warning); }
  }
}

async function registerTestRunWithin(request, runDirectory, env) {
  if (request.requestMessageId !== undefined) {
    validateRequestMessageId(request.requestMessageId);
    if (!hasTermalContext(env)) {
      throw new Error("registration error: selected test requests require their native TermAl host");
    }
  }
  let codexHeaders = {};
  let requireSelectedBinding = false;
  if (request.requestMessageId !== undefined && (env.CODEX_THREAD_ID || env.CODEX_TOOL_CALL_ID)) {
    if (!env.CODEX_THREAD_ID || !env.CODEX_TOOL_CALL_ID) {
      throw new Error("registration error: selected test launch lacks the original Codex thread or tool call; no tests started");
    }
    codexHeaders = {
      "x-termal-codex-thread": env.CODEX_THREAD_ID,
      "x-termal-codex-call": env.CODEX_TOOL_CALL_ID,
    };
    requireSelectedBinding = true;
  }
  if (request.typedLaunchStamp !== undefined) {
    validateTypedLaunchStamp(request.typedLaunchStamp);
    if (!hasTermalContext(env) || request.requestMessageId !== undefined
        || request.input !== "commit" || request.detached !== false) {
      throw new Error("registration error: automatic typed launches require their native host and a foreground committed input");
    }
  }
  if (!hasTermalContext(env)) {
    const registration = { state: "untracked", reason: "standalone invocation has no TermAl host/session environment" };
    console.log(`UNTRACKED ${request.runId}: ${registration.reason}`);
    return registration;
  }
  const configuration = hostConfiguration(env);
  const { session, url } = configuration;
  if (request.owner !== session) throw new Error("registration error: launching session differs from the run owner");
  // Both attempts send these exact bytes and operation identity. A lost ACK
  // or validated pending write cannot create another logical registration.
  const body = JSON.stringify({ runId: request.runId, runDirectory,
    ...(request.requestMessageId === undefined ? {} : { requestMessageId: request.requestMessageId }),
    ...(request.typedLaunchStamp === undefined ? {} : { typedLaunchStamp: request.typedLaunchStamp }) });
  const identity = requestIdentity(request);
  const budgetMs = request.sourceOwner === undefined ? registrationBudgetMs : sourceRegistrationBudgetMs;
  const deadline = Date.now() + budgetMs;
  const diagnostics = new RegistrationDiagnostics(request, deadline, "registration", budgetMs);
  let pendingFailure;
  const terminalFailure = (error, signal) => {
    const failure = diagnostics.failure(error, signal);
    // A failed recovery response cannot settle the earlier enqueued write.
    // Keep its validated identity without hiding the latest failure diagnostics.
    if (pendingFailure) {
      failure.durabilityPending = pendingFailure.durabilityPending;
      if (pendingFailure.stateLock) failure.stateLock = pendingFailure.stateLock;
    }
    return failure;
  };
  for (let attempt = 0; attempt < 2; attempt += 1) {
    if (Date.now() >= deadline) {
      throw terminalFailure(pendingFailure
        ?? responseFailure("aborted", "registration budget exhausted; no tests started"));
    }
    diagnostics.attempt = attempt + 1;
    diagnostics.enter("post_headers", "unavailable");
    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), Math.max(1, deadline - Date.now()));
    let definitiveRefusal = false;
    try {
      const response = await fetch(url, {
        method: "POST",
        headers: {
          "content-type": "application/json",
          "x-termal-registration-operation": diagnostics.operationId,
          "x-termal-registration-attempt": String(diagnostics.attempt),
          ...codexHeaders,
        },
        body,
        signal: controller.signal,
        redirect: "error",
      });
      diagnostics.enter("post_body", response.status);
      if (!response.ok) {
        definitiveRefusal = true;
        throw await httpFailure(response, diagnostics, controller.signal);
      }
      // Malformed or unsupported ACK content never authorizes replay.
      const acknowledgement = await readResponse(response);
      definitiveRefusal = true;
      diagnostics.enter("post_validation");
      validateAcknowledgement(acknowledgement, request.runId);
      const causalBinding = validateCausalBinding(request, acknowledgement.causalBinding, {
        requireSelectedBinding, phase: diagnostics.phase,
      });
      const run = await queryRegisteredRun(request, runDirectory, configuration, deadline, diagnostics, causalBinding);
      diagnostics.enter("post_immutable");
      if (requestIdentity(request) !== identity) throw new Error("registration error: immutable request changed during acknowledgement");
      diagnostics.success();
      console.log(`TRACKED ${request.runId}`);
      // Whether the host bound the run to a held claim, as its registration
      // view says; absent when the host does not report it (a host built
      // before the view carried it). Advisory for the summary only.
      const bound = typeof run.bound === "boolean" ? { bound: run.bound } : {};
      return { state: "registered", contract, version, runId: request.runId, registered: true, initiatingSessionId: session,
        hostOrigin: configuration.base.origin, runDirectory, requestIdentity: identity, ...bound,
        ...(causalBinding === undefined ? {} : { causalBinding }) };
    } catch (error) {
      if (error.durabilityPending) {
        pendingFailure = error;
        if (attempt === 0 && Date.now() < deadline) continue;
        throw terminalFailure(error, controller.signal);
      }
      if (definitiveRefusal || error.message.startsWith("registration error:")) {
        throw terminalFailure(error, controller.signal);
      }
      if (attempt === 1 || Date.now() >= deadline) {
        throw terminalFailure(error, controller.signal);
      }
    } finally {
      clearTimeout(timeout);
    }
  }
  throw new Error("registration error: host acknowledgement is unresolved; no tests started");
}

export async function validateRunRegistration(request, env, runDirectory) {
  if (request.requestMessageId !== undefined) validateRequestMessageId(request.requestMessageId);
  if (request.registration?.state === "registered"
      && request.registration.runId === request.runId
      && request.registration.initiatingSessionId === request.owner) {
    const configuration = hostConfiguration(env);
    validateAcknowledgement(request.registration, request.runId);
    if (configuration.session === request.owner && request.registration.hostOrigin === configuration.base.origin
        && request.registration.requestIdentity === requestIdentity(request)
        && pathIdentity(request.registration.runDirectory) === pathIdentity(runDirectory)) {
      // Recheck visibility before worker preflight too: a replaced or rolled
      // back host cannot be bypassed by a local receipt from the parent.
      const deadline = Date.now() + registrationBudgetMs;
      const diagnostics = new RegistrationDiagnostics(request, deadline, "preflight_confirmation");
      const causalBinding = validateCausalBinding(request, request.registration.causalBinding);
      await queryRegisteredRun(request, runDirectory, configuration, deadline, diagnostics, causalBinding);
      diagnostics.success();
      return;
    }
  } else if (!hasTermalContext(env) && request.registration?.state === "untracked") {
    return;
  }
  throw new Error("registration error: this execution has no matching acknowledged registration");
}
