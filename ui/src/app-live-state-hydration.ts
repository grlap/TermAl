// Owns: small helpers/constants and release of the existing hydration flight.
// Does not own: hydration fetch effects, adoption side effects, or retry timers.
// Split from: ui/src/app-live-state.ts.

import type {
  AdoptSessionsOptions,
  AdoptStateOptions,
} from "./app-live-state-types";
import { queuedPromptCanRun } from "./queued-prompt-runnable";
import type { PromptDeliveryView, Session, StateSessionSummary } from "./types";

// Only a mounted queue notice knows whether an ambiguous receipt is live or
// silent history, and when its reading interval has finished.
type AmbiguousNoticeReader = (sessionId: string, receipt: PromptDeliveryView, queued: boolean) => boolean;
const ambiguousNoticeReaders = new Set<AmbiguousNoticeReader>();

export function registerAmbiguousNoticeReader(reader: AmbiguousNoticeReader) {
  ambiguousNoticeReaders.add(reader);
  return () => { ambiguousNoticeReaders.delete(reader); };
}

export function needsQueueReceipt(session: Session | undefined): boolean {
  if (!session?.promptDeliveries?.length) return false;
  const queue = session.pendingPrompts ?? [];
  const head = queue.find(prompt =>
    !prompt.localOnly && queuedPromptCanRun(prompt.id, session.promptDeliveries));
  const queuedIds = new Set(queue.map(prompt => prompt.id));
  return session.promptDeliveries.some(receipt => {
    const queued = queuedIds.has(receipt.promptId);
    if (receipt.disposition === "ambiguous") {
      for (const reader of ambiguousNoticeReaders) {
        if (reader(session.id, receipt, queued)) return true;
      }
    }
    // Promotion can remove the prompt before the provider acknowledges it.
    return receipt.disposition === "handingOff" ||
      (receipt.disposition === "pending" && (receipt.promptId === head?.id || !queued));
  });
}

export function queueHydrationAfterSummary(
  previous: Session | undefined,
  summary: StateSessionSummary,
): SessionHydrationOptions | undefined {
  if (!previous || summary.sessionMutationStamp == null ||
      previous.sessionMutationStamp === summary.sessionMutationStamp) return;

  // Promotion removes the head before the provider acknowledges delivery.
  // Later summaries can change its receipt without changing the queue or body.
  const sameBody = summary.bodySeq != null && summary.bodySeq === previous.bodySeq &&
    summary.bodySeqEpoch != null && summary.bodySeqEpoch === previous.bodySeqEpoch;
  const stampAdvanced = previous.sessionMutationStamp != null && summary.sessionMutationStamp > previous.sessionMutationStamp;
  if (stampAdvanced && sameBody && summary.queueProjectionHash != null && needsQueueReceipt(previous)) {
    return { queueAfterCurrent: true, forceTailRepair: true, refreshQueueReceipt: true };
  }

  const queueChanged = summary.queueProjectionHash == null
    ? !!previous.pendingPrompts?.length || previous.queuePaused !== summary.queuePaused
    : previous.queueProjectionHash !== summary.queueProjectionHash;
  if (queueChanged) return { queueAfterCurrent: true };
}

export type SessionHydrationOptions = {
  allowDivergentTextRepairAfterNewerRevision?: boolean;
  forceTailRepair?: boolean;
  /** The summary omitted a changed receipt. A certified transcript cannot satisfy this read. */
  refreshQueueReceipt?: boolean;
  ownerTailRead?: boolean;
  queueAfterCurrent?: boolean;
  /** Sent by the periodic backstop; every other tail read is new demand. */
  backstopTailRead?: boolean;
};

// Shared by the hook and its deterministic delivery model. No second flight
// registry or proof token is introduced; every terminal path frees this slot.
export function releaseSessionHydrationFlight(active: Set<string>, sessionId: string) {
  active.delete(sessionId);
}

// The task-end request decision is shared with the delivery model. Keep demand
// lazy so blocked requests do not evaluate it, just as in the hook's guard.
export function shouldRequestSessionTailRead(options: {
  mounted: boolean;
  inFlight: boolean;
  retryPending: boolean;
  needsTailRead: () => boolean;
}): boolean {
  return options.mounted && !options.inFlight && !options.retryPending && options.needsTailRead();
}

export function resolveAdoptStateSessionOptions(
  options: AdoptStateOptions | undefined,
  serverInstanceChanged: boolean,
): AdoptSessionsOptions {
  return {
    ...options,
    disableMutationStampFastPath:
      serverInstanceChanged || options?.disableMutationStampFastPath === true,
    // A server-instance change is the canonical "we just observed a
    // backend restart" signal. Persisted sessions arrive with a cleared
    // `sessionMutationStamp`, so the summary reconcile cannot otherwise
    // tell whether the local transcript matches the server's
    // authoritative content. Forcing `messagesLoaded: false` re-arms the
    // visible-session hydration effect so /api/sessions/{id} repaints
    // the active pane instead of leaving stale streaming content
    // visible until the user hard-refreshes.
    forceMessagesUnloaded:
      serverInstanceChanged || options?.forceMessagesUnloaded === true,
    // Delegated child sessions are durable for result inspection, but restored
    // workspace layouts should not reopen historical reviewer panes after a
    // browser or backend restart. They remain openable explicitly from the
    // delegation card in the current UI session.
    pruneDelegatedChildWorkspaceTabs: serverInstanceChanged,
  };
}

/** First retry after a metadata-only hydration response. Exported for tests. */
export const SESSION_HYDRATION_FIRST_RETRY_DELAY_MS = 50;
export const SESSION_HYDRATION_RETRY_DELAYS_MS = [
  SESSION_HYDRATION_FIRST_RETRY_DELAY_MS,
  250,
  1000,
  3000,
] as const;
export const SESSION_HYDRATION_MAX_RETRY_ATTEMPTS =
  SESSION_HYDRATION_RETRY_DELAYS_MS.length;
