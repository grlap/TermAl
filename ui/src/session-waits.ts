// Unified read-only session wait model (W1) consumed by both the session UI
// and the agent inventory (`termal_list_sessions`). Owns the wire types,
// process-local view-sequence watermark (`SessionWaitsWatermark`), delta
// reducer, and the single pure renderer over host-projected `SessionWaitView`
// records. Performs no polling, timers, HTTP detail fetches, or history scans.

export type SessionWaitKind = "delegations" | "testRuns";
export type SessionWaitMode = "all" | "any";
export type SessionWaitRegistrationState = "pending" | "resumedAwaitingEvidence" | "consumed";
export type SessionWaitDeliveryState = "awaitingCondition" | "resumeQueuedStartUnknown"
  | "queued" | "started" | "unknown" | "stopped";
export type SessionWaitMemberOrigin =
  | { kind: "local" }
  | { kind: "remote"; hostId: string; hostGeneration: number };
export type SessionWaitMemberCondition =
  | "outstanding"
  | "satisfied"
  | "needsAttention"
  | "unknown";
export type SessionWaitRunVerdict = "pass" | "fail" | "unknown" | "none";
export type SessionWaitRunEvidence =
  | "pending"
  | "received"
  | "settled"
  | "unassociated"
  | "rejected"
  | "refusedByHost"
  | "unknown"
  | "notApplicable";

export interface SessionWaitMemberView {
  id: string;
  origin: SessionWaitMemberOrigin;
  condition: SessionWaitMemberCondition;
  reason: string;
  verdict?: SessionWaitRunVerdict;
  evidence?: SessionWaitRunEvidence;
  awaitingRecord?: boolean;
}

export interface SessionWaitView {
  waitId: string;
  kind: SessionWaitKind;
  sessionId: string;
  projectId?: string | null;
  hostId?: string | null;
  hostGeneration?: number | null;
  mode: SessionWaitMode;
  title?: string | null;
  createdAt: string;
  registration: SessionWaitRegistrationState;
  members: SessionWaitMemberView[];
  satisfiedCount: number;
  attentionCount: number;
  totalCount: number;
  delivery: SessionWaitDeliveryState;
  resume?: {
    milestone: "firstResume" | "recordFollowUp";
    promptId: string;
    canResume?: boolean;
    disposition: "pending" | "handingOff" | "accepted" | "ambiguous" | "rejected";
    messageId?: string | null;
    turnGeneration?: number | null;
    reason?: string | null;
  };
}

export type SessionWaitsMap = Readonly<Record<string, readonly SessionWaitView[]>>;

export interface SessionWaitsUpdatedDelta {
  type: "sessionWaitsUpdated";
  revision: number;
  serverInstanceId: string;
  seq: number;
  sessionId: string;
  waits: SessionWaitView[];
}

/**
 * Orders session wait snapshots and `sessionWaitsUpdated` deltas by the
 * producer's process-local `seq` within one `serverInstanceId`, rather than
 * global `revision` (acknowledgement writes can update waits at unchanged
 * global revision `R`). Tracks both the highest adopted baseline snapshot
 * sequence and per-session delta sequences ahead of that baseline so a tab
 * joining an already-open shared SSE stream merges its initial snapshot with
 * any newer per-session replacements or removals instead of dropping
 * unaffected sessions or undoing newer ACKs.
 */
export class SessionWaitsWatermark {
  private serverInstanceId: string | null = null;
  private baselineSeq: number | null = null;
  private perSessionSeq = new Map<string, number>();

  private useServer(serverInstanceId: string) {
    if (serverInstanceId && serverInstanceId !== this.serverInstanceId) {
      this.serverInstanceId = serverInstanceId;
      this.baselineSeq = null;
      this.perSessionSeq.clear();
    }
  }

  adoptSnapshot(
    seq: number,
    serverInstanceId: string,
    current: SessionWaitsMap,
    snapshot: SessionWaitsMap,
  ): { adopted: boolean; next: SessionWaitsMap } {
    const serverChanged = Boolean(serverInstanceId && serverInstanceId !== this.serverInstanceId);
    this.useServer(serverInstanceId);
    if (this.baselineSeq !== null && seq < this.baselineSeq) {
      return { adopted: false, next: current };
    }
    this.baselineSeq = seq;
    const baseCurrent = serverChanged ? {} : current;
    let merged: Record<string, readonly SessionWaitView[]> | null = null;
    for (const [sessionId, deltaSeq] of Array.from(this.perSessionSeq.entries())) {
      if (deltaSeq <= seq) {
        this.perSessionSeq.delete(sessionId);
        continue;
      }
      if (!merged) {
        merged = { ...snapshot };
      }
      if (sessionId in baseCurrent) {
        merged[sessionId] = baseCurrent[sessionId];
      } else {
        delete merged[sessionId];
      }
    }
    return { adopted: true, next: merged ?? snapshot };
  }

  adoptOptionalSnapshot(
    seq: number,
    serverInstanceId: string,
    current: SessionWaitsMap,
    snapshot: SessionWaitsMap | undefined,
  ): { adopted: boolean; next: SessionWaitsMap } {
    if (snapshot !== undefined) {
      return this.adoptSnapshot(seq, serverInstanceId, current, snapshot);
    }
    const serverChanged = Boolean(serverInstanceId && serverInstanceId !== this.serverInstanceId);
    this.useServer(serverInstanceId);
    if (serverChanged) {
      return { adopted: true, next: {} };
    }
    return { adopted: false, next: current };
  }

  applyDelta(
    current: SessionWaitsMap,
    delta: SessionWaitsUpdatedDelta,
  ): { applied: boolean; next: SessionWaitsMap } {
    const serverChanged = Boolean(
      delta.serverInstanceId && delta.serverInstanceId !== this.serverInstanceId,
    );
    this.useServer(delta.serverInstanceId);
    if (this.baselineSeq !== null && delta.seq <= this.baselineSeq) {
      return { applied: false, next: current };
    }
    const priorSessionSeq = this.perSessionSeq.get(delta.sessionId);
    if (priorSessionSeq !== undefined && delta.seq <= priorSessionSeq) {
      return { applied: false, next: current };
    }
    this.perSessionSeq.set(delta.sessionId, delta.seq);
    const baseCurrent = serverChanged ? {} : current;
    return { applied: true, next: applySessionWaitsDelta(baseCurrent, delta) };
  }

  currentBaselineSeq(): number | null {
    return this.baselineSeq;
  }
}

export function applySessionWaitsDelta(
  current: SessionWaitsMap,
  delta: SessionWaitsUpdatedDelta,
): SessionWaitsMap {
  if (delta.waits.length === 0) {
    if (!(delta.sessionId in current)) {
      return current;
    }
    const next: Record<string, readonly SessionWaitView[]> = { ...current };
    delete next[delta.sessionId];
    return next;
  }
  return {
    ...current,
    [delta.sessionId]: delta.waits,
  };
}

export function areSessionWaitsMapsEqual(a: SessionWaitsMap, b: SessionWaitsMap): boolean {
  if (a === b) return true;
  return JSON.stringify(a) === JSON.stringify(b);
}

function formatMemberReason(reason: string): string {
  switch (reason) {
    case "recordMissing":
      return "record missing";
    case "processGone":
      return "process gone";
    case "resultsUnreadable":
      return "results unreadable";
    case "noPid":
      return "no pid";
    case "heartbeatStale":
      return "heartbeat stale";
    case "remoteConflict":
      return "remote conflict";
    case "completionPending":
      return "completion pending";
    case "observationUnavailable":
      return "observation unavailable";
    case "producerUnsupported":
      return "producer unsupported";
    default:
      return reason;
  }
}

function formatEvidenceLabel(evidence: SessionWaitRunEvidence): string {
  switch (evidence) {
    case "refusedByHost":
      return "refused by host";
    case "notApplicable":
      return "not applicable";
    default:
      return evidence;
  }
}

function formatSessionWaitMember(member: SessionWaitMemberView): string {
  const details: string[] = [];
  if (member.origin.kind === "remote") {
    details.push(`remote ${member.origin.hostId}`);
  }
  if (member.condition === "needsAttention") {
    details.push(`needs attention: ${formatMemberReason(member.reason)}`);
  } else if (member.condition === "unknown") {
    details.push(`unknown: ${formatMemberReason(member.reason)}`);
  } else {
    details.push(formatMemberReason(member.reason));
  }
  if (member.verdict && member.verdict !== "none") {
    details.push(`verdict ${member.verdict}`);
  }
  if (member.evidence && member.evidence !== "notApplicable") {
    details.push(`evidence ${formatEvidenceLabel(member.evidence)}`);
  }
  if (member.awaitingRecord) {
    details.push("awaiting record");
  }
  return `${member.id} (${details.join(", ")})`;
}

/**
 * Single pure UI renderer for a session's host-projected pending waits.
 * Preserves wait kind, mode, registration/delivery facts, completion vs
 * attention counts, and per-member order, origin, condition, reason, verdict,
 * and evidence without computing wait state on the client.
 */
export function formatSessionWaitsPrompt(waits: readonly SessionWaitView[]): string | null {
  if (waits.length === 0) {
    return null;
  }
  return waits
    .map((wait) => {
      if (wait.resume) {
        const { milestone, promptId, disposition, reason, messageId, turnGeneration } = wait.resume;
        const label = milestone === "recordFollowUp" ? "Verification follow-up" : "Wait resume";
        const turn = wait.delivery === "started" ? ` · message ${messageId} · turn ${turnGeneration}` : "";
        const members = wait.members.map(formatSessionWaitMember).join(", ");
        return `${label} ${wait.delivery} · ${wait.waitId} · ${promptId} (${disposition})${turn}${reason ? ` · ${reason}` : ""} · ${members}`;
      }
      const noun =
        wait.kind === "delegations"
          ? wait.totalCount === 1
            ? "delegated session"
            : "delegated sessions"
          : wait.totalCount === 1
            ? "test run"
            : "test runs";
      const header =
        wait.kind === "delegations"
          ? `Waiting for ${wait.mode} of ${wait.totalCount} ${noun}`
          : `Waiting for ${wait.mode} ${noun}`;
      const progressParts = [`${wait.satisfiedCount}/${wait.totalCount} done`];
      if (wait.attentionCount > 0) {
        progressParts.push(`${wait.attentionCount} needs attention`);
      }
      if (wait.delivery === "resumeQueuedStartUnknown") {
        progressParts.push("resumed, awaiting evidence (turn start unknown)");
      } else if (wait.registration === "resumedAwaitingEvidence") {
        progressParts.push("awaiting verification record");
      }
      const members = wait.members.map(formatSessionWaitMember).join(", ");
      const title = wait.title?.trim();
      const titleSuffix = title ? ` — ${title}` : "";
      return `${header} (${progressParts.join(", ")}): ${members}${titleSuffix}`;
    })
    .join("; ");
}

export function isActiveSessionWait(wait: SessionWaitView): boolean {
  return wait.registration !== "consumed" || wait.delivery === "queued" || wait.delivery === "unknown";
}

export function canStopSessionWait(waits: readonly SessionWaitView[]): boolean {
  return waits.some((wait) => wait.registration !== "consumed" || wait.delivery === "queued");
}

export function describeSessionWaitActivity(waits: readonly SessionWaitView[]): {
  label: string;
  prompt: string;
} | null {
  const pending = waits.filter((wait) => wait.registration !== "consumed");
  const reports = waits.filter((wait) => wait.delivery === "queued" || wait.delivery === "unknown");
  if (pending.length === 0 && reports.length === 0) return null;
  const awaiting = new Set(pending
    .filter((wait) => wait.registration === "resumedAwaitingEvidence")
    .map((wait) => wait.waitId));
  const accepted = waits.filter((wait) =>
    wait.kind === "testRuns" && wait.delivery === "started" &&
    wait.resume?.milestone === "firstResume" && awaiting.has(wait.waitId));
  const prompt = formatSessionWaitsPrompt([...reports, ...pending, ...accepted]);
  if (!prompt) {
    return null;
  }
  if (reports.length > 0) {
    const label = reports.some((wait) => wait.delivery === "unknown")
      ? "has an unconfirmed wait resume"
      : "has a queued wait resume";
    return { label, prompt };
  }
  const hasDelegations = pending.some((wait) => wait.kind === "delegations");
  const hasTestRuns = pending.some((wait) => wait.kind === "testRuns");
  const label =
    hasDelegations && hasTestRuns
      ? "is waiting for delegated sessions and test runs"
      : hasDelegations
        ? "is waiting for delegated sessions"
        : "is waiting for test runs";
  return { label, prompt };
}
