// Owns queue notices beside the composer. Ordinary queued prompts stay in the transcript.
// Split from AgentSessionPanel.tsx.
import { useId, useLayoutEffect, useMemo, useState, type ReactNode } from "react";
import { registerAmbiguousNoticeReader } from "../app-live-state-hydration";
import { hasDeliveryStatusRow } from "../queued-prompt-runnable";
import { useSessionRecordSnapshot } from "../session-store";
import { useTemporaryConversationNotices } from "../use-temporary-conversation-notices";
import type { PendingPrompt, PromptDeliveryView, QueueResumeChoice } from "../types";
import type { AgentSessionPanelProps } from "./AgentSessionPanel.types";
import { MessageSlot } from "./session-message-leaves";
import { PendingPromptCard, QueuePausedIndicator } from "./session-activity-cards";
import { PromptDeliveryRow } from "./PromptDeliveryRow";
import { useStableEvent } from "./use-stable-event";
import "./session-queue-status.css";

const EMPTY_PROMPTS: readonly PendingPrompt[] = [];
const DEFAULT_REASON = "This delivery record does not authorize sending the prompt again.";

function temporaryKey(delivery: PromptDeliveryView, disposition = delivery.disposition) {
  return JSON.stringify([delivery.promptId, delivery.attempt, disposition]);
}

function attemptKey(delivery: PromptDeliveryView) {
  return JSON.stringify([delivery.promptId, delivery.attempt]);
}

function isAmbiguous(delivery: PromptDeliveryView) {
  return delivery.disposition === "ambiguous";
}

function settledNotice(previous: PromptDeliveryView, current?: PromptDeliveryView) {
  const wasAmbiguous = previous.disposition === "ambiguous";
  const prefix = wasAmbiguous ? "Delivery was uncertain · " : "";
  if (current?.attempt === previous.attempt) {
    switch (current.disposition) {
      case "pending": return { label: prefix + "Prompt queued", reason: current.reason ?? "The prompt is queued for delivery." };
      case "rejected": return { label: prefix + "Prompt delivery rejected", reason: current.reason ?? "The handoff was rejected." };
      case "accepted": return { label: prefix + "Prompt accepted by provider", reason: current.reason ?? DEFAULT_REASON };
    }
  }
  return { label: wasAmbiguous ? "Delivery was uncertain" : "Prompt handoff ended", reason: "This delivery notice is no longer active." };
}

type Props = Pick<AgentSessionPanelProps, "activeSessionId" | "onCancelQueuedPrompt"
  | "conversationSearchQuery" | "conversationSearchActiveItemKey" | "conversationSearchMatchedItemKeys"
  | "onConversationSearchItemMount" | "onOpenMailbox"> & {
  resumableWaitId?: string;
  onResumeSessionQueue?: (sessionId: string, choice?: QueueResumeChoice) => void;
};

export function SessionQueueStatus(props: Props) {
  return <QueueStatusForSession key={props.activeSessionId} {...props} />;
}

function QueueStatusForSession({ activeSessionId, resumableWaitId, onResumeSessionQueue, onCancelQueuedPrompt, onOpenMailbox = () => {},
  conversationSearchQuery, conversationSearchActiveItemKey, conversationSearchMatchedItemKeys,
  onConversationSearchItemMount }: Props) {
  const session = useSessionRecordSnapshot(activeSessionId);
  const prompts = session?.pendingPrompts ?? EMPTY_PROMPTS;
  const deliveries = useMemo(() => new Map(session?.promptDeliveries?.map(row => [row.promptId, row])), [session?.promptDeliveries]);
  // A receipt outlives its queue entry. Existing ambiguous receipts in the
  // first body snapshot are history; newly observed attempts are live notices.
  const ambiguousKeys = useMemo(() => new Set(Array.from(deliveries.values())
    .filter(row => row.disposition === "ambiguous").map(row => temporaryKey(row))), [deliveries]);
  // Even a bounded transcript tail carries the complete receipt projection.
  const hasReceiptSnapshot = !!session &&
    (session.promptDeliveries !== undefined || session.promptHistoryRedacted !== true);
  const [quietReceipts, setQuietReceipts] = useState<ReadonlySet<string> | null>(null);
  useLayoutEffect(() => {
    if (!hasReceiptSnapshot) return;
    setQuietReceipts(previous => {
      if (!previous) return ambiguousKeys;
      const retained = new Set([...previous].filter(key => ambiguousKeys.has(key)));
      return retained.size === previous.size ? previous : retained;
    });
  }, [ambiguousKeys, hasReceiptSnapshot]);
  const active = useMemo(() => {
    const queued = new Set(prompts.map(prompt => prompt.id));
    const rows = new Map<string, PromptDeliveryView>();
    for (const row of deliveries.values()) {
      if (row.disposition !== "ambiguous" && row.disposition !== "handingOff") continue;
      const key = temporaryKey(row);
      if (queued.has(row.promptId) ||
          (row.disposition === "ambiguous" && quietReceipts && !quietReceipts.has(key))) rows.set(key, row);
    }
    return rows;
  }, [deliveries, prompts, quietReceipts]);
  const atTail = !!session && !session.hasNewerHistory;
  const { displayed, releaseHold, onFirstPresentation, hasFinishedReadingInterval } = useTemporaryConversationNotices(active, {
    canDisplay: atTail,
    minimumVisibleMs: 5000,
    requirePresentation: true,
    retainUntilPresented: isAmbiguous,
  });
  const readsAmbiguity = useStableEvent((sessionId: string, row: PromptDeliveryView, queued: boolean) => {
    if (sessionId !== activeSessionId || !atTail) return false;
    const key = temporaryKey(row);
    return queued || (quietReceipts !== null && !quietReceipts.has(key) && !hasFinishedReadingInterval(key));
  });
  useLayoutEffect(() => registerAmbiguousNoticeReader(readsAmbiguity), [readsAmbiguity]);
  const [collapseVersion, setCollapseVersion] = useState(0);
  const cards: ReactNode[] = [];
  let pause: ReactNode = null;
  let searchReveal: string | null = null;
  if (session) {
    // Send inserts a local prompt before the server releases the old Stop latch.
    const confirmedCount = prompts.filter(prompt => {
      const disposition = deliveries.get(prompt.id)?.disposition;
      return !prompt.localOnly && (disposition === undefined || disposition === "pending");
    }).length;
    if (confirmedCount && !session.sourceTrackingRecovery &&
        session.status !== "active" && session.status !== "approval" && session.status !== "stopping") {
      if (session.queuePaused) {
        pause = <QueuePausedIndicator agent={session.agent} preview={session.preview} queuedCount={confirmedCount}
          onResume={() => onResumeSessionQueue?.(session.id)} />;
      } else if (resumableWaitId && onResumeSessionQueue && deliveries.get(resumableWaitId)?.disposition === "pending") {
        const prompt = prompts.find(row => row.id === resumableWaitId && !row.localOnly);
        const { sessionMutationStamp } = session;
        if (prompt && typeof sessionMutationStamp === "number") {
          pause = (
            <article className="activity-card activity-card-queue-paused" role="status">
              <details className="queue-pause-details">
                <summary>Wait result ready to resume</summary>
                <p>Resume to send the queued result to this session.</p>
              </details>
              <button type="button" className="queue-resume-button" aria-label="Resume wait result"
                onClick={() => onResumeSessionQueue(session.id, { prompt, sessionMutationStamp })}>
                Resume
              </button>
            </article>
          );
        }
      }
    }
  }

  if (session && atTail) {
    // Keep the same list position and React key while a presented attempt settles.
    // The hook preserves observation order even after the queue removes a prompt.
    const notices = new Map<string, { row: PromptDeliveryView; previous?: PromptDeliveryView; prompt?: PendingPrompt }>();
    for (const previous of displayed.values()) notices.set(attemptKey(previous), { row: previous, previous });
    for (const prompt of prompts) {
      const row = deliveries.get(prompt.id);
      if (!row || !hasDeliveryStatusRow(row.disposition)) continue;
      if (row.disposition !== "accepted" && !displayed.has(temporaryKey(row))) continue;
      const key = attemptKey(row);
      notices.set(key, { row, previous: notices.get(key)?.previous, prompt });
    }
    for (const [key, { row, previous, prompt }] of notices) {
      // With no queued prompt there is nothing to act on. Announce the
      // receipt once, even if it remains in the server's delivery history.
      if (!prompt && hasFinishedReadingInterval(temporaryKey(row))) continue;
      let label = "Prompt handoff in progress";
      let reason = row.reason ?? DEFAULT_REASON;
      const live = active.has(temporaryKey(row));
      if (previous && ((!prompt && !live) || (row.disposition === "accepted" && previous.disposition === "ambiguous"))) {
        ({ label, reason } = settledNotice(previous, deliveries.get(row.promptId)));
      } else if (row.disposition === "ambiguous") label = "Delivery outcome unknown";
      else if (row.disposition === "accepted") label = "Prompt accepted by provider";
      const hasPromptBody = prompt && row.disposition !== "handingOff" && !session.messages.some(message => message.id === prompt.id);
      const itemKey = hasPromptBody ? `pendingPrompt:${row.promptId}` : undefined;
      const selected = !!itemKey && conversationSearchActiveItemKey === itemKey;
      if (selected && conversationSearchQuery) {
        searchReveal = JSON.stringify([itemKey, conversationSearchQuery]);
      }
      const dismiss = () => {
        if (row.disposition === "ambiguous") {
          // The durable receipt may remain once the server removes the dismissed prompt.
          setQuietReceipts(previous => new Set(previous).add(temporaryKey(row)));
        }
        for (const [key, notice] of displayed) {
          if (notice.promptId === row.promptId) releaseHold(key);
        }
        onCancelQueuedPrompt(session.id, row.promptId);
      };
      cards.push(
        <MessageSlot key={key} alwaysWrap itemKey={itemKey} isSearchActive={selected}
          isSearchMatch={!!itemKey && conversationSearchMatchedItemKeys.has(itemKey)} onSearchItemMount={onConversationSearchItemMount}>
          <PromptDeliveryRow label={label} reason={reason} collapseVersion={collapseVersion}
            onFirstVisible={previous ? onFirstPresentation(temporaryKey(previous)) : undefined}
            onDismiss={prompt && row.disposition !== "handingOff" ? dismiss : undefined}
            searchRevealQuery={selected ? conversationSearchQuery : null}
            promptContent={hasPromptBody && (
              <PendingPromptCard prompt={prompt} sessionId={session.id} onOpenMailbox={onOpenMailbox}
                searchQuery={conversationSearchQuery} searchHighlightTone={selected ? "active" : "match"} />
            )}
          />
        </MessageSlot>,
      );
    }
  }

  return (
    <div className="session-queue-status">
      {(pause || cards.length > 0) && <div className="queue-status-overlay">
        {pause}
        {cards.length > 0 && <QueueStatusList cards={cards} searchReveal={searchReveal}
          onCollapse={() => setCollapseVersion(version => version + 1)} />}
      </div>}
    </div>
  );
}

function QueueStatusList({ cards, searchReveal, onCollapse }: {
  cards: ReactNode[]; searchReveal: string | null; onCollapse: () => void;
}) {
  const listId = useId();
  const multiple = cards.length > 1;
  const [manuallyExpanded, setManuallyExpanded] = useState(false);
  const [hiddenSearch, setHiddenSearch] = useState<string | null>(null);
  if (!multiple && manuallyExpanded) setManuallyExpanded(false);
  if (hiddenSearch !== null && hiddenSearch !== searchReveal) setHiddenSearch(null);
  const expanded = multiple && (manuallyExpanded || (searchReveal !== null && searchReveal !== hiddenSearch));
  function toggleList() {
    setManuallyExpanded(!expanded);
    if (expanded) {
      setHiddenSearch(searchReveal);
      onCollapse();
    }
  }
  return (
    <div className="queue-status-controls">
      <div className="queue-status-list" id={listId} data-expanded={expanded}
        onClickCapture={event => {
          if (multiple && event.target instanceof Element &&
              event.target.closest(".prompt-delivery-row-toggle[aria-expanded='false']")) setManuallyExpanded(true);
        }}>
        {cards}
      </div>
      {multiple && (
        <button type="button" className="queue-status-count" aria-controls={listId}
          aria-expanded={expanded} onClick={toggleList}>
          {expanded ? "Collapse" : `${cards.length} notices`}
        </button>
      )}
    </div>
  );
}
