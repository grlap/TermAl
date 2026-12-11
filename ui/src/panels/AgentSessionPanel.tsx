import {
  Fragment,
  memo,
  useCallback,
  useDeferredValue,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type ComponentPropsWithoutRef,
  type KeyboardEvent as ReactKeyboardEvent,
  type MouseEvent as ReactMouseEvent,
} from "react";
import {
  findNewPendingCreatedConversationMarker,
  type PendingCreatedConversationMarker,
} from "./agent-session-panel-helpers";
import { SessionComposer } from "./AgentSessionPanel.composer";
import { PromptDeliveryRow } from "./PromptDeliveryRow";
import { MessageSlot, PanelEmptyState } from "./session-message-leaves";
import {
  PendingPromptCard,
  QueuePausedIndicator,
} from "./session-activity-cards";
import { SourceTrackingRecoveryIndicator } from "./source-tracking-recovery-card";
import { VirtualizedConversationMessageList } from "./VirtualizedConversationMessageList";
import { type RenderMessageCard } from "./virtualized-conversation-types";
import { usePendingUserInputSubmissions } from "./pending-user-input-submissions";
import { CheckpointScrollbarDots } from "./CheckpointScrollbarDots";
import { useConversationHistoryScroll } from "./useConversationHistoryScroll";
import {
  CONVERSATION_MESSAGE_ENTRY_REVEAL_CLASS_NAME,
  useConversationMessageRevealIds,
  useConversationMessageRevealOnMount,
} from "./conversation-message-reveal";
import {
  ConversationMarkerFloatingWindow,
  findActivatableConversationMarkerContextMenuTrigger,
  findConversationMarkerContextMenuTrigger,
  groupConversationMarkersByMessageId,
  shouldOpenConversationMarkerContextMenu,
  sortConversationMarkersForNavigation,
  useConversationMarkerJump,
  useConversationMarkerContextMenu,
} from "./conversation-markers";
import {
  MessageNavigationProvider,
  usePagedMessageNavigation,
  type MessageNavigationContextValue,
} from "./conversation-navigation";
import {
  requestSessionHistoryNewerPage,
  requestSessionHistoryOlderPage,
  requestSessionHistoryAroundPage,
} from "../session-history-demand";
import { writeResponseBoardMessageDragData } from "../response-board";
import { useResponseBoardSourceNavigation } from "./response-board-source-navigation";
import {
  renderHighlightedText,
  type SearchHighlightTone,
} from "../search-highlight";
import {
  commandMessagesForPaneViewMode,
  diffMessagesForPaneViewMode,
} from "../SessionPaneView.messages";
import { useSessionRecordSnapshot } from "../session-store";
import { useTemporaryConversationNotices } from "../use-temporary-conversation-notices";
import { publishMessageStackUnloadedHistory } from "./message-stack-loaded-history";
import { useStableEvent } from "./use-stable-event";
import {
  includeUndeferredMessageTail,
  useInitialActiveTranscriptMessages,
  type HistoryEstimatePx,
} from "./useInitialActiveTranscriptMessages";
import { MessageMetaMarkerMenuProvider } from "../message-meta-marker-menu-context";
import { normalizeConversationMarkerColor } from "../conversation-marker-colors";
import {
  cancelPendingSessionTranscriptCommit,
  noteSessionTranscriptCommitted,
  sessionTranscriptCommitToken,
} from "../session-hydration-performance";
import type {
  PendingPrompt,
  PromptDeliveryView,
  ConversationMarker,
  CreateConversationMarkerOptions,
} from "../types";
import type {
  AgentSessionPanelFooterProps,
  AgentSessionPanelProps,
  ConversationMessageListProps,
  SessionBodyProps,
  SessionConversationPageProps,
} from "./AgentSessionPanel.types";

const EMPTY_PENDING_PROMPTS: readonly PendingPrompt[] = [];
const EMPTY_CONVERSATION_MARKERS: readonly ConversationMarker[] = [];
const NOOP_CREATE_CONVERSATION_MARKER = () => {};
const NOOP_DELETE_CONVERSATION_MARKER = () => {};
const NOOP_PIN_RESPONSE_BOARD_MESSAGE = () => {};
const NOOP_OPEN_MAILBOX = () => {};
const NOOP_RESUME_SESSION_QUEUE = () => {};
function temporaryDeliveryKey(delivery: PromptDeliveryView | undefined) {
  return delivery?.disposition === "ambiguous" || delivery?.disposition === "handingOff"
    ? JSON.stringify([delivery.promptId, delivery.attempt, delivery.disposition])
    : null;
}

function deliveryNoticeLabel(disposition: PromptDeliveryView["disposition"] | undefined) {
  if (disposition === "ambiguous") return "Delivery outcome unknown";
  if (disposition === "accepted") return "Prompt accepted by provider";
  return "Prompt handoff in progress";
}

const DEFAULT_DELIVERY_REASON = "This delivery record does not authorize sending the prompt again.";

function clearedDeliveryNotice(previous: PromptDeliveryView, current?: PromptDeliveryView) {
  switch (current?.disposition) {
    case "pending":
      return { label: "Prompt queued", reason: current.reason ?? "The prompt is queued for delivery." };
    case "rejected":
      return { label: "Prompt delivery rejected", reason: current.reason ?? "The handoff was rejected." };
    case "accepted":
      return { label: "Prompt accepted by provider", reason: current.reason ?? DEFAULT_DELIVERY_REASON };
    default:
      return {
        label: previous.disposition === "handingOff" ? "Prompt handoff ended" : "Delivery notice cleared",
        reason: "This delivery notice is no longer active.",
      };
  }
}

// Preserve the transcript's existing virtualization threshold independently
// of checkpoint presentation and bounded-history hydration.
const CONVERSATION_VIRTUALIZATION_MIN_MESSAGES = 30;

function ConversationMessageRevealShell({
  className,
  messageId,
  revealScopeKey,
  revealInCurrentCommit,
  revealUserScrollGeneration,
  userScrollGeneration,
  ...props
}: ComponentPropsWithoutRef<"div"> & {
  messageId: string;
  revealScopeKey: string;
  revealInCurrentCommit: boolean;
  revealUserScrollGeneration: number;
  userScrollGeneration: number;
}) {
  // The class is a mount property, not live render state. A streamed update to
  // the same message keeps the element and must neither cancel nor replay its
  // one-shot fade; a later virtualizer remount asks the session watermark again
  // and receives false for an identity the reader has already seen.
  const shouldReveal = useConversationMessageRevealOnMount({
    messageId,
    revealScopeKey,
    revealInCurrentCommit,
    revealUserScrollGeneration,
    userScrollGeneration,
  });
  return (
    <div
      {...props}
      className={`${className ?? ""}${shouldReveal ? ` ${CONVERSATION_MESSAGE_ENTRY_REVEAL_CLASS_NAME}` : ""}`}
    />
  );
}

export function AgentSessionPanel({
  paneId,
  viewMode,
  activeSessionId,
  liveTailPinned = true,
  onOverviewNavigateStart,
  scrollStateKey = `${paneId}:${viewMode}:${activeSessionId ?? "empty"}`,
  isLoading,
  isUpdating,
  commandMessages: fallbackCommandMessages,
  diffMessages: fallbackDiffMessages,
  scrollContainerRef,
  virtualizerHandleRef,
  onApprovalDecision,
  onUserInputSubmit,
  onMcpElicitationSubmit,
  onCodexAppRequestSubmit,
  onCancelQueuedPrompt,
  onResumeSessionQueue = NOOP_RESUME_SESSION_QUEUE,
  onCreateConversationMarker = NOOP_CREATE_CONVERSATION_MARKER,
  onDeleteConversationMarker = NOOP_DELETE_CONVERSATION_MARKER,
  onPinResponseBoardMessage = NOOP_PIN_RESPONSE_BOARD_MESSAGE,
  onOpenMailbox = NOOP_OPEN_MAILBOX,
  onSessionSettingsChange,
  conversationSearchQuery,
  conversationSearchMatchedItemKeys,
  conversationSearchActiveItemKey,
  onConversationSearchItemMount,
  renderCommandCard,
  renderDiffCard,
  renderMessageCard,
  renderPromptSettings,
}: AgentSessionPanelProps): JSX.Element {
  const stableOnApprovalDecision = useStableEvent(onApprovalDecision);
  const stableOnUserInputSubmit = useStableEvent(onUserInputSubmit);
  // The pane owns submission claims so switching away from a session cannot
  // remount its conversation with the same request enabled while the first
  // HTTP submission is still in flight.
  const {
    trackedUserInputSubmit,
    pendingUserInputMessageIds,
  } = usePendingUserInputSubmissions(
    activeSessionId,
    stableOnUserInputSubmit,
  );
  const stableOnMcpElicitationSubmit = useStableEvent(onMcpElicitationSubmit);
  const stableOnCodexAppRequestSubmit = useStableEvent(onCodexAppRequestSubmit);
  const stableOnCancelQueuedPrompt = useStableEvent(onCancelQueuedPrompt);
  const stableOnResumeSessionQueue = useStableEvent(onResumeSessionQueue);
  const stableOnCreateConversationMarker = useStableEvent(
    onCreateConversationMarker,
  );
  const stableOnDeleteConversationMarker = useStableEvent(
    onDeleteConversationMarker,
  );
  const stableOnPinResponseBoardMessage = useStableEvent(
    onPinResponseBoardMessage,
  );
  const stableOnOpenMailbox = useStableEvent(onOpenMailbox);
  const stableOnSessionSettingsChange = useStableEvent(onSessionSettingsChange);
  const stableOnOverviewNavigateStart = useStableEvent(() => onOverviewNavigateStart?.());

  return (
    <SessionBody
      paneId={paneId}
      viewMode={viewMode}
      scrollContainerRef={scrollContainerRef}
      virtualizerHandleRef={virtualizerHandleRef}
      activeSessionId={activeSessionId}
      liveTailPinned={liveTailPinned}
      onOverviewNavigateStart={stableOnOverviewNavigateStart}
      scrollStateKey={scrollStateKey}
      isLoading={isLoading}
      isUpdating={isUpdating}
      commandMessages={fallbackCommandMessages}
      diffMessages={fallbackDiffMessages}
      onApprovalDecision={stableOnApprovalDecision}
      onUserInputSubmit={trackedUserInputSubmit}
      pendingUserInputMessageIds={pendingUserInputMessageIds}
      onMcpElicitationSubmit={stableOnMcpElicitationSubmit}
      onCodexAppRequestSubmit={stableOnCodexAppRequestSubmit}
      onCancelQueuedPrompt={stableOnCancelQueuedPrompt}
      onResumeSessionQueue={stableOnResumeSessionQueue}
      onCreateConversationMarker={stableOnCreateConversationMarker}
      onDeleteConversationMarker={stableOnDeleteConversationMarker}
      onPinResponseBoardMessage={stableOnPinResponseBoardMessage}
      onOpenMailbox={stableOnOpenMailbox}
      onSessionSettingsChange={stableOnSessionSettingsChange}
      conversationSearchQuery={conversationSearchQuery}
      conversationSearchMatchedItemKeys={conversationSearchMatchedItemKeys}
      conversationSearchActiveItemKey={conversationSearchActiveItemKey}
      onConversationSearchItemMount={onConversationSearchItemMount}
      renderCommandCard={renderCommandCard}
      renderDiffCard={renderDiffCard}
      renderMessageCard={renderMessageCard}
      renderPromptSettings={renderPromptSettings}
    />
  );
}

export const AgentSessionPanelFooter = memo(function AgentSessionPanelFooter({
  paneId,
  viewMode,
  isPaneActive,
  activeSessionId,
  formatByteSize,
  isSending,
  isStopping,
  isSessionBusy,
  canStopWaitingSession = false,
  isUpdating,
  showNewResponseIndicator,
  newResponseIndicatorLabel,
  newResponseIndicatorQueuedCount,
  footerModeLabel,
  onScrollToLatest,
  onDraftCommit,
  onDraftAttachmentRemove,
  isRefreshingModelOptions,
  isEngramMcpRevocationPending = false,
  modelOptionsError,
  agentCommands,
  hasLoadedAgentCommands,
  isRefreshingAgentCommands,
  agentCommandsError,
  onRefreshSessionModelOptions,
  onRefreshAgentCommands,
  onSend,
  canSpawnDelegation = false,
  onSpawnDelegation,
  onSessionSettingsChange,
  onStopSession,
  onPaste,
}: AgentSessionPanelFooterProps): JSX.Element {
  if (viewMode === "session") {
    return (
      <SessionComposer
        paneId={paneId}
        isPaneActive={isPaneActive}
        sessionId={activeSessionId}
        formatByteSize={formatByteSize}
        isSending={isSending}
        isStopping={isStopping}
        isSessionBusy={isSessionBusy}
        canStopWaitingSession={canStopWaitingSession}
        isUpdating={isUpdating}
        showNewResponseIndicator={showNewResponseIndicator}
        newResponseIndicatorLabel={newResponseIndicatorLabel}
        newResponseIndicatorQueuedCount={newResponseIndicatorQueuedCount}
        onScrollToLatest={onScrollToLatest}
        onDraftCommit={onDraftCommit}
        onDraftAttachmentRemove={onDraftAttachmentRemove}
        isRefreshingModelOptions={isRefreshingModelOptions}
        isEngramMcpRevocationPending={isEngramMcpRevocationPending}
        modelOptionsError={modelOptionsError}
        agentCommands={agentCommands}
        hasLoadedAgentCommands={hasLoadedAgentCommands}
        isRefreshingAgentCommands={isRefreshingAgentCommands}
        agentCommandsError={agentCommandsError}
        onRefreshSessionModelOptions={onRefreshSessionModelOptions}
        onRefreshAgentCommands={onRefreshAgentCommands}
        onSend={onSend}
        canSpawnDelegation={canSpawnDelegation}
        onSpawnDelegation={onSpawnDelegation}
        onSessionSettingsChange={onSessionSettingsChange}
        onStopSession={onStopSession}
        onPaste={onPaste}
      />
    );
  }

  return (
    <footer className="pane-footer-note">
      <p className="composer-hint">
        This tile is in {footerModeLabel.toLowerCase()} mode. Use the Session
        tab to send prompts.
      </p>
    </footer>
  );
});

const SessionBody = memo(
  function SessionBody({
    paneId,
    viewMode,
    scrollContainerRef,
    virtualizerHandleRef,
    activeSessionId,
    liveTailPinned,
    onOverviewNavigateStart,
    scrollStateKey,
    isLoading,
    isUpdating,
    commandMessages: fallbackCommandMessages,
    diffMessages: fallbackDiffMessages,
    onApprovalDecision,
    onUserInputSubmit,
    pendingUserInputMessageIds,
    onMcpElicitationSubmit,
    onCodexAppRequestSubmit,
    onCancelQueuedPrompt,
    onResumeSessionQueue,
    onCreateConversationMarker,
    onDeleteConversationMarker,
    onPinResponseBoardMessage,
    onOpenMailbox,
    onSessionSettingsChange,
    conversationSearchQuery,
    conversationSearchMatchedItemKeys,
    conversationSearchActiveItemKey,
    onConversationSearchItemMount,
    renderCommandCard,
    renderDiffCard,
    renderMessageCard,
    renderPromptSettings,
  }: SessionBodyProps): JSX.Element | null {
    const activeSession = useSessionRecordSnapshot(activeSessionId);
    const commandMessages = useMemo(
      () =>
        activeSession
          ? commandMessagesForPaneViewMode(viewMode, activeSession)
          : fallbackCommandMessages,
      [activeSession, fallbackCommandMessages, viewMode],
    );
    const diffMessages = useMemo(
      () =>
        activeSession
          ? diffMessagesForPaneViewMode(viewMode, activeSession)
          : fallbackDiffMessages,
      [activeSession, fallbackDiffMessages, viewMode],
    );
    if (!activeSession) {
      return (
        <PanelEmptyState
          title={isLoading ? "Connecting to backend" : "Ready for a session"}
          body={
            isLoading
              ? "Fetching session state from the Rust backend."
              : "Click a session on the left to open it in the active tile."
          }
        />
      );
    }

    if (viewMode === "session") {
      return (
        <>
          <SessionConversation
            key={activeSession.id}
            renderMessageCard={renderMessageCard}
            session={activeSession}
            liveTailPinned={liveTailPinned}
            onOverviewNavigateStart={onOverviewNavigateStart}
            scrollStateKey={scrollStateKey}
            scrollContainerRef={scrollContainerRef}
            virtualizerHandleRef={virtualizerHandleRef}
            isActive
            isLoading={isLoading}
            onApprovalDecision={onApprovalDecision}
            onUserInputSubmit={onUserInputSubmit}
            pendingUserInputMessageIds={pendingUserInputMessageIds}
            onMcpElicitationSubmit={onMcpElicitationSubmit}
            onCodexAppRequestSubmit={onCodexAppRequestSubmit}
            onCancelQueuedPrompt={onCancelQueuedPrompt}
            onResumeSessionQueue={onResumeSessionQueue}
            onCreateConversationMarker={onCreateConversationMarker}
            onDeleteConversationMarker={onDeleteConversationMarker}
            onPinResponseBoardMessage={onPinResponseBoardMessage}
            onOpenMailbox={onOpenMailbox}
            conversationSearchQuery={conversationSearchQuery}
            conversationSearchMatchedItemKeys={
              conversationSearchMatchedItemKeys
            }
            conversationSearchActiveItemKey={conversationSearchActiveItemKey}
            onConversationSearchItemMount={onConversationSearchItemMount}
          />
        </>
      );
    }

    if (viewMode === "prompt") {
      return (
        renderPromptSettings(
          paneId,
          activeSession,
          isUpdating,
          onSessionSettingsChange,
        ) ?? (
          <PanelEmptyState
            title="No prompt settings"
            body="Prompt controls are only available for supported agent sessions."
          />
        )
      );
    }

    if (viewMode === "commands") {
      return commandMessages.length > 0 ? (
        <>
          {commandMessages.map((message) => (
            <MessageSlot key={message.id}>
              {renderCommandCard(message)}
            </MessageSlot>
          ))}
        </>
      ) : (
        <PanelEmptyState
          title="No commands yet"
          body="This tile is filtered to command executions. Send a prompt that runs tools and they will show up here."
        />
      );
    }

    if (viewMode === "diffs") {
      return diffMessages.length > 0 ? (
        <>
          {diffMessages.map((message) => (
            <MessageSlot key={message.id}>
              {renderDiffCard(message)}
            </MessageSlot>
          ))}
        </>
      ) : (
        <PanelEmptyState
          title="No diffs yet"
          body="This tile is filtered to file changes. When the agent edits or creates files, the diffs will appear here."
        />
      );
    }

    return null;
  },
  (previous, next) =>
    previous.paneId === next.paneId &&
    previous.viewMode === next.viewMode &&
    previous.scrollContainerRef === next.scrollContainerRef &&
    previous.virtualizerHandleRef === next.virtualizerHandleRef &&
    previous.activeSessionId === next.activeSessionId &&
    previous.liveTailPinned === next.liveTailPinned &&
    previous.onOverviewNavigateStart === next.onOverviewNavigateStart &&
    previous.scrollStateKey === next.scrollStateKey &&
    previous.isLoading === next.isLoading &&
    previous.isUpdating === next.isUpdating &&
    previous.commandMessages === next.commandMessages &&
    previous.diffMessages === next.diffMessages &&
    previous.onApprovalDecision === next.onApprovalDecision &&
    previous.onUserInputSubmit === next.onUserInputSubmit &&
    previous.pendingUserInputMessageIds ===
      next.pendingUserInputMessageIds &&
    previous.onMcpElicitationSubmit === next.onMcpElicitationSubmit &&
    previous.onCodexAppRequestSubmit === next.onCodexAppRequestSubmit &&
    previous.onPinResponseBoardMessage === next.onPinResponseBoardMessage &&
    previous.onOpenMailbox === next.onOpenMailbox &&
    previous.onCancelQueuedPrompt === next.onCancelQueuedPrompt &&
    previous.onResumeSessionQueue === next.onResumeSessionQueue &&
    previous.onCreateConversationMarker === next.onCreateConversationMarker &&
    previous.onDeleteConversationMarker === next.onDeleteConversationMarker &&
    previous.onSessionSettingsChange === next.onSessionSettingsChange &&
    previous.conversationSearchQuery === next.conversationSearchQuery &&
    previous.conversationSearchMatchedItemKeys ===
      next.conversationSearchMatchedItemKeys &&
    previous.conversationSearchActiveItemKey ===
      next.conversationSearchActiveItemKey &&
    previous.onConversationSearchItemMount ===
      next.onConversationSearchItemMount &&
    (previous.viewMode !== "commands" ||
      previous.renderCommandCard === next.renderCommandCard) &&
    (previous.viewMode !== "diffs" ||
      previous.renderDiffCard === next.renderDiffCard) &&
    (previous.viewMode !== "session" ||
      previous.renderMessageCard === next.renderMessageCard) &&
    (previous.viewMode !== "prompt" ||
      previous.renderPromptSettings === next.renderPromptSettings),
  // Render callbacks are invoked during render, so they stay in normal React
  // dataflow. Compare only the renderer that can affect the active view mode;
  // event handlers above are committed stable callbacks. In session view the
  // message renderer intentionally tracks streaming flags, so active streaming
  // chunks can re-render SessionBody; the conversation page still defers the
  // visible message list before rendering heavy message content.
);

type DeliveryNotices = {
  deliveries: ReadonlyMap<string, PromptDeliveryView>;
  active: ReadonlyMap<string, PromptDeliveryView>;
  displayed: ReadonlyMap<string, PromptDeliveryView>;
  releaseHold: (key: string) => void;
};

function SessionConversation(props: SessionConversationPageProps) {
  const { session, isLoading } = props;
  const pendingPrompts = session.pendingPrompts ?? EMPTY_PENDING_PROMPTS;
  const deliveries = useMemo(() => new Map(
    (session.promptDeliveries ?? []).map(delivery => [delivery.promptId, delivery]),
  ), [session.promptDeliveries]);
  const hasNewerHistory = session.hasNewerHistory ?? false;
  // Keep timing at the session boundary so the last notice can finish its
  // hold before the transcript goes back to the ordinary empty-state view.
  const active = useMemo(() => {
    const entries = new Map<string, PromptDeliveryView>();
    for (const { id } of pendingPrompts) {
      const delivery = deliveries.get(id);
      const key = temporaryDeliveryKey(delivery);
      if (key !== null && delivery) entries.set(key, delivery);
    }
    return entries;
  }, [deliveries, pendingPrompts]);
  const { displayed, releaseHold } = useTemporaryConversationNotices(active, { canDisplay: !hasNewerHistory });
  const deliveryNotices = useMemo(() => ({ deliveries, active, displayed, releaseHold }),
    [deliveries, active, displayed, releaseHold]);

  if (session.messages.length === 0 && pendingPrompts.length === 0 &&
      (hasNewerHistory || displayed.size === 0) && !session.sourceTrackingRecovery) {
    return (
      <PanelEmptyState
        title={isLoading ? "Connecting to backend" : "Live session is ready"}
        body={isLoading
          ? "Fetching session state from the Rust backend."
          : `Send a prompt to ${session.agent} and this tile will fill with live cards.`}
      />
    );
  }
  return <SessionConversationPage {...props} deliveryNotices={deliveryNotices} />;
}

const SessionConversationPage = memo(
  function SessionConversationPage({
    renderMessageCard,
    session,
    liveTailPinned,
    onOverviewNavigateStart,
    scrollStateKey,
    scrollContainerRef,
    virtualizerHandleRef,
    isActive,
    isLoading,
    onApprovalDecision,
    onUserInputSubmit,
    pendingUserInputMessageIds,
    onMcpElicitationSubmit,
    onCodexAppRequestSubmit,
    onCancelQueuedPrompt,
    onResumeSessionQueue,
    onCreateConversationMarker,
    onDeleteConversationMarker,
    onPinResponseBoardMessage,
    onOpenMailbox,
    conversationSearchQuery,
    conversationSearchMatchedItemKeys,
    conversationSearchActiveItemKey,
    onConversationSearchItemMount,
    deliveryNotices,
  }: SessionConversationPageProps & { deliveryNotices: DeliveryNotices }) {
    const stableOnPinResponseBoardMessage = useStableEvent(
      onPinResponseBoardMessage,
    );
    const pendingPrompts = session.pendingPrompts ?? EMPTY_PENDING_PROMPTS;
    const { deliveries, active: temporaryDeliveries, displayed: displayedDeliveries,
      releaseHold: releaseDeliveryHold } = deliveryNotices;
    const deferredMessages = useDeferredValue(session.messages);
    const visibleMarkers = session.markers ?? EMPTY_CONVERSATION_MARKERS;
    const baseVisibleMessages = isActive
      ? includeUndeferredMessageTail(deferredMessages, session.messages)
      : session.messages;
    // The history scroll below owns these values; page demand reads them.
    const historyEstimatePxRef = useRef<HistoryEstimatePx>({ before: 0, after: 0 });
    const {
      hasOlderHistory,
      hasNewerHistory,
      messages: visibleMessages,
      requestOlderTranscriptPage,
    } = useInitialActiveTranscriptMessages({
      isActive,
      messages: baseVisibleMessages,
      hasOlderHistory: session.hasOlderHistory,
      hasNewerHistory: session.hasNewerHistory,
      scrollContainerRef,
      historyEstimatePxRef,
      sessionId: session.id,
    });
    const renderablePendingPrompts = useMemo(() => {
      if (temporaryDeliveries.size === 0) return pendingPrompts;
      return pendingPrompts.filter(({ id }) => {
        const key = temporaryDeliveryKey(deliveries.get(id));
        return key === null || displayedDeliveries.has(key);
      });
    }, [deliveries, displayedDeliveries, pendingPrompts, temporaryDeliveries]);
    const transcriptCommitToken = sessionTranscriptCommitToken(session);
    useLayoutEffect(() => {
      if (
        isActive &&
        transcriptCommitToken !== null &&
        visibleMessages.length > 0
      ) {
        noteSessionTranscriptCommitted(
          session.id,
          transcriptCommitToken,
          visibleMessages.length,
        );
      }
    }, [isActive, session.id, transcriptCommitToken, visibleMessages.length]);
    useEffect(() => {
      if (!isActive) {
        cancelPendingSessionTranscriptCommit(session.id);
        return;
      }
      return () => cancelPendingSessionTranscriptCommit(session.id);
    }, [isActive, session.id]);
    // Pending prompts are the live tail's queued follow-ups, NOT bulk history — keep
    // them undeferred. The message list defers its bulk for streaming perf but always
    // splices the undeferred tail back in (`includeUndeferredMessageTail` below); the
    // pending queue had no such escape hatch, so the old `useDeferredValue(pendingPrompts)`
    // was starved by the continuous message-stream updates during an active turn and the
    // queued prompt stayed invisible until the turn stopped. The queue is tiny and only
    // changes on queue/dequeue (never per streamed token), so rendering it immediately
    // costs nothing. Regression from 089e9ed; do not re-defer this.
    // A bounded historical window is not the live tail. Do not splice live-only
    // cards beneath stale history; the pane-level "Jump to latest" affordance
    // owns reattachment to a bounded current tail.
    const visiblePendingPromptsBase = hasNewerHistory
      ? EMPTY_PENDING_PROMPTS
      : renderablePendingPrompts;
    const visibleMessageIds = useMemo(
      () => new Set(visibleMessages.map((message) => message.id)),
      [visibleMessages],
    );
    const visiblePendingPrompts = useMemo(() => {
      if (
        visiblePendingPromptsBase.length === 0 ||
        visibleMessages.length === 0
      ) {
        return visiblePendingPromptsBase;
      }

      const filteredPendingPrompts = visiblePendingPromptsBase.filter(
        (prompt) => !visibleMessageIds.has(prompt.id),
      );
      return filteredPendingPrompts.length === visiblePendingPromptsBase.length
        ? visiblePendingPromptsBase
        : filteredPendingPrompts;
    }, [visibleMessages.length, visibleMessageIds, visiblePendingPromptsBase]);
    const isTurnActive =
      session.status === "active" ||
      session.status === "approval" ||
      session.status === "stopping";
    const conversationMessageCount = Math.max(
      session.messageCount ?? 0,
      visibleMessages.length,
    );
    const conversationMessageStartIndex =
      session.messageStartIndex ??
      (hasNewerHistory && !hasOlderHistory
        ? 0
        : Math.max(0, conversationMessageCount - visibleMessages.length));
    const visiblePendingPromptIds = useMemo(
      () => visiblePendingPrompts.map((prompt) => prompt.id),
      [visiblePendingPrompts],
    );
    // A window that reaches the live end has no newer history below it; a
    // count ahead of its messages (a reply or prompt not yet rendered) is not
    // estimated space to scroll into past the conversation's end.
    const historyMessageCount = hasNewerHistory
      ? conversationMessageCount
      : Math.min(conversationMessageCount, conversationMessageStartIndex + visibleMessages.length);
    const conversationHistoryScroll = useConversationHistoryScroll({
      isActive,
      messageCount: historyMessageCount,
      messageStartIndex: conversationMessageStartIndex,
      renderedMessageCount: visibleMessages.length,
      scrollContainerRef,
      scrollStateKey,
      sessionId: session.id,
      onNavigateStart: onOverviewNavigateStart,
      tailFollowIntent: liveTailPinned,
      virtualizerHandleRef,
    });
    useLayoutEffect(() => {
      historyEstimatePxRef.current = {
        before: conversationHistoryScroll.prefixHeight,
        after: conversationHistoryScroll.suffixHeight,
        heldAtViewport: conversationHistoryScroll.heldAtViewport,
      };
      const stack = scrollContainerRef.current;
      if (stack) {
        publishMessageStackUnloadedHistory(stack, historyEstimatePxRef.current);
      }
      // Every commit: the stack node can change without the estimates changing.
    });
    const messageRevealUserScrollGeneration =
      conversationHistoryScroll.virtualizerHandleRef.current?.getUserScrollGeneration() ??
      0;
    const messageRevealIds = useConversationMessageRevealIds({
      isActive,
      isTurnActive,
      messages: visibleMessages,
      pendingPromptIds: visiblePendingPromptIds,
      revealScopeKey: scrollStateKey,
      userScrollGeneration: messageRevealUserScrollGeneration,
    });
    const markersByMessageId = useMemo(
      () => groupConversationMarkersByMessageId(visibleMarkers),
      [visibleMarkers],
    );
    const sortedMarkers = useMemo(
      () =>
        sortConversationMarkersForNavigation(
          visibleMarkers,
          visibleMessages,
          conversationMessageStartIndex,
        ),
      [visibleMarkers, visibleMessages, conversationMessageStartIndex],
    );
    // activeMarkerId selects a persisted marker; activeMarkerMessageId
    // drives the message-shell highlight immediately, including the create flow
    // before the backend emits the new marker. pendingCreatedMarkers tie that
    // immediate highlight to markers that appear after create so color follows the
    // newest create instead of an older marker on the same message.
    const [activeMarkerId, setActiveMarkerId] = useState<string | null>(null);
    const [activeMarkerMessageId, setActiveMarkerMessageId] = useState<
      string | null
    >(null);
    const [pendingCreatedMarkers, setPendingCreatedMarkers] = useState<
      PendingCreatedConversationMarker[]
    >([]);
    const pendingCreatedMarkersRef = useRef<PendingCreatedConversationMarker[]>(
      [],
    );
    const pendingCreatedMarkerSequenceRef = useRef(0);
    const [markerPanelVisibilityOverride, setMarkerPanelVisibilityOverride] =
      useState<boolean | null>(null);
    const conversationPageRef = useRef<HTMLDivElement | null>(null);
    const markerPanelFocusRestoreFrameRef = useRef<number | null>(null);
    // null follows the auto-show heuristic; explicit booleans come from the
    // message-header context menu.
    const isMarkerPanelVisible =
      markerPanelVisibilityOverride ?? sortedMarkers.length > 0;
    const setPendingConversationMarkerCreates = useCallback(
      (nextPendingMarkers: PendingCreatedConversationMarker[]) => {
        pendingCreatedMarkersRef.current = nextPendingMarkers;
        setPendingCreatedMarkers(nextPendingMarkers);
      },
      [],
    );
    const clearPendingConversationMarkerCreate = useCallback(
      (localId: number) => {
        const currentPendingMarkers = pendingCreatedMarkersRef.current;
        const failedMarker = currentPendingMarkers.find(
          (marker) => marker.localId === localId,
        );
        if (!failedMarker) {
          return;
        }
        const nextPendingMarkers = currentPendingMarkers.filter(
          (marker) => marker.localId !== localId,
        );
        setPendingConversationMarkerCreates(nextPendingMarkers);
        if (
          currentPendingMarkers[currentPendingMarkers.length - 1]?.localId ===
          localId
        ) {
          setActiveMarkerMessageId(
            nextPendingMarkers[nextPendingMarkers.length - 1]?.messageId ??
              null,
          );
        }
      },
      [setPendingConversationMarkerCreates],
    );
    const handleCreateConversationMarker = useCallback(
      (
        targetSessionId: string,
        messageId: string,
        options?: CreateConversationMarkerOptions,
      ) => {
        let localPendingMarkerId: number | null = null;
        if (targetSessionId === session.id) {
          const messageMarkers = markersByMessageId.get(messageId) ?? [];
          pendingCreatedMarkerSequenceRef.current += 1;
          localPendingMarkerId = pendingCreatedMarkerSequenceRef.current;
          setActiveMarkerId(null);
          setActiveMarkerMessageId(messageId);
          setPendingConversationMarkerCreates([
            ...pendingCreatedMarkersRef.current,
            {
              localId: localPendingMarkerId,
              messageId,
              name: options?.name?.trim() || null,
              existingMarkerIds: new Set(
                messageMarkers.map((marker) => marker.id),
              ),
            },
          ]);
        }
        const createResult = onCreateConversationMarker(
          targetSessionId,
          messageId,
          options,
        );
        if (localPendingMarkerId !== null) {
          void Promise.resolve(createResult).then(
            (accepted) => {
              if (accepted === false) {
                clearPendingConversationMarkerCreate(localPendingMarkerId);
              }
            },
            () => clearPendingConversationMarkerCreate(localPendingMarkerId),
          );
        }
      },
      [
        clearPendingConversationMarkerCreate,
        markersByMessageId,
        onCreateConversationMarker,
        session.id,
        setPendingConversationMarkerCreates,
      ],
    );
    const {
      contextMenuNode: markerContextMenuNode,
      openContextMenu: openMarkerContextMenu,
    } = useConversationMarkerContextMenu({
      isActive,
      isMarkerPanelVisible,
      markersByMessageId,
      onCreateConversationMarker: handleCreateConversationMarker,
      onDeleteConversationMarker,
      onPinResponseBoardMessage: stableOnPinResponseBoardMessage,
      onSetMarkerPanelVisible: setMarkerPanelVisibilityOverride,
      scrollContainerRef,
      sessionId: session.id,
      visibleMessageIds,
    });
    const requestMarkerHistoryWindow = useCallback(
      (position: number) =>
        requestSessionHistoryAroundPage(session.id, position),
      [session.id],
    );
    const {
      handleConversationItemMount,
      jumpToMarker: jumpToConversationMarker,
      jumpToMessageId,
    } = useConversationMarkerJump({
      historyWindowKey: `${visibleMessages[0]?.id ?? ""}:${visibleMessages[visibleMessages.length - 1]?.id ?? ""}:${hasOlderHistory}`,
      messageStartIndex: conversationMessageStartIndex,
      onMissingMessageJump: requestOlderTranscriptPage,
      onConversationSearchItemMount,
      requestMarkerHistoryAround: requestMarkerHistoryWindow,
      scrollContainerRef,
      sessionId: session.id,
      virtualizerHandleRef: conversationHistoryScroll.virtualizerHandleRef,
    });
    useResponseBoardSourceNavigation({
      jumpToMessageId,
      requestHistoryAround: requestMarkerHistoryWindow,
      scrollContainerRef,
      sessionId: session.id,
      subscriberKey: conversationPageRef,
      virtualizerHandleRef: conversationHistoryScroll.virtualizerHandleRef,
    });
    const requestOlderPromptNavigationPage = useCallback(
      () => requestSessionHistoryOlderPage(session.id),
      [session.id],
    );
    const requestNewerPromptNavigationPage = useCallback(
      () => requestSessionHistoryNewerPage(session.id),
      [session.id],
    );
    const messageNavigationContextValue: MessageNavigationContextValue =
      usePagedMessageNavigation({
        hasNewerHistory,
        hasOlderHistory,
        jumpToMessageId,
        messages: session.messages,
        requestNewerPage: requestNewerPromptNavigationPage,
        requestOlderPage: requestOlderPromptNavigationPage,
        sessionId: session.id,
      });

    useEffect(() => {
      if (
        activeMarkerId &&
        !visibleMarkers.some((marker) => marker.id === activeMarkerId)
      ) {
        setActiveMarkerId(null);
        setActiveMarkerMessageId(null);
        setPendingConversationMarkerCreates([]);
      }
    }, [activeMarkerId, setPendingConversationMarkerCreates, visibleMarkers]);

    useEffect(() => {
      if (pendingCreatedMarkers.length === 0 || activeMarkerId) {
        return;
      }
      const usedMarkerIds = new Set<string>();
      let changed = false;
      const nextPendingMarkers = pendingCreatedMarkers.map((pendingMarker) => {
        if (pendingMarker.resolvedMarkerId) {
          usedMarkerIds.add(pendingMarker.resolvedMarkerId);
          return pendingMarker;
        }
        const messageMarkers =
          markersByMessageId.get(pendingMarker.messageId) ?? [];
        const createdMarker = findNewPendingCreatedConversationMarker(
          messageMarkers,
          pendingMarker,
          usedMarkerIds,
        );
        if (!createdMarker) {
          return pendingMarker;
        }
        usedMarkerIds.add(createdMarker.id);
        changed = true;
        return {
          ...pendingMarker,
          resolvedMarkerId: createdMarker.id,
        };
      });
      const latestPendingMarker =
        nextPendingMarkers[nextPendingMarkers.length - 1] ?? null;
      if (latestPendingMarker?.resolvedMarkerId) {
        setActiveMarkerId(latestPendingMarker.resolvedMarkerId);
        setActiveMarkerMessageId(latestPendingMarker.messageId);
        setPendingConversationMarkerCreates([]);
        return;
      }
      if (changed) {
        setPendingConversationMarkerCreates(nextPendingMarkers);
      }
    }, [
      activeMarkerId,
      markersByMessageId,
      pendingCreatedMarkers,
      setPendingConversationMarkerCreates,
    ]);

    useEffect(() => {
      setActiveMarkerId(null);
      setActiveMarkerMessageId(null);
      setPendingConversationMarkerCreates([]);
      setMarkerPanelVisibilityOverride(null);
    }, [session.id, setPendingConversationMarkerCreates]);

    const cancelMarkerPanelFocusRestore = useCallback(() => {
      if (markerPanelFocusRestoreFrameRef.current !== null) {
        window.cancelAnimationFrame(markerPanelFocusRestoreFrameRef.current);
        markerPanelFocusRestoreFrameRef.current = null;
      }
    }, []);

    useEffect(() => {
      return cancelMarkerPanelFocusRestore;
    }, [cancelMarkerPanelFocusRestore, session.id]);

    const hideMarkerPanelAndRestoreFocus = useCallback(() => {
      setMarkerPanelVisibilityOverride(false);
      cancelMarkerPanelFocusRestore();
      markerPanelFocusRestoreFrameRef.current = window.requestAnimationFrame(
        () => {
          markerPanelFocusRestoreFrameRef.current = null;
          conversationPageRef.current?.focus({ preventScroll: true });
        },
      );
    }, [cancelMarkerPanelFocusRestore]);

    const jumpToMarker = useCallback(
      (marker: ConversationMarker) => {
        setActiveMarkerId(marker.id);
        setActiveMarkerMessageId(marker.messageId);
        setPendingConversationMarkerCreates([]);
        jumpToConversationMarker(marker);
      },
      [jumpToConversationMarker, setPendingConversationMarkerCreates],
    );

    const navigateMarkerByOffset = useCallback(
      (offset: -1 | 1) => {
        if (sortedMarkers.length === 0) {
          return;
        }
        const currentIndex =
          activeMarkerId === null
            ? -1
            : sortedMarkers.findIndex((marker) => marker.id === activeMarkerId);
        const fallbackIndex = offset > 0 ? 0 : sortedMarkers.length - 1;
        const nextIndex =
          currentIndex === -1
            ? fallbackIndex
            : (currentIndex + offset + sortedMarkers.length) %
              sortedMarkers.length;
        jumpToMarker(sortedMarkers[nextIndex]);
      },
      [activeMarkerId, jumpToMarker, sortedMarkers],
    );

    const renderMarkedMessageCard = useCallback<RenderMessageCard>(
      (
        message,
        preferImmediateHeavyRender,
        onMessageApprovalDecision,
        onMessageUserInputSubmit,
        onMessageMcpElicitationSubmit,
        onMessageCodexAppRequestSubmit,
        userInputSubmissionPending,
      ) => {
        const currentUserScrollGeneration =
          conversationHistoryScroll.virtualizerHandleRef.current?.getUserScrollGeneration() ??
          0;
        const rendered = renderMessageCard(
          message,
          preferImmediateHeavyRender,
          onMessageApprovalDecision,
          onMessageUserInputSubmit,
          onMessageMcpElicitationSubmit,
          onMessageCodexAppRequestSubmit,
          userInputSubmissionPending,
        );
        if (!rendered) {
          return null;
        }
        const messageMarkers = markersByMessageId.get(message.id) ?? [];
        const latestPendingCreatedMarker =
          pendingCreatedMarkers[pendingCreatedMarkers.length - 1] ?? null;
        const pendingActiveMessageMarker =
          !activeMarkerId &&
          latestPendingCreatedMarker?.messageId === message.id &&
          latestPendingCreatedMarker.resolvedMarkerId
            ? (messageMarkers.find(
                (marker) =>
                  marker.id === latestPendingCreatedMarker.resolvedMarkerId,
              ) ?? null)
            : null;
        const activeMessageMarker = activeMarkerId
          ? (messageMarkers.find((marker) => marker.id === activeMarkerId) ??
            null)
          : pendingActiveMessageMarker;
        const isActiveMarkerMessage =
          activeMessageMarker !== null || activeMarkerMessageId === message.id;
        const activeMarkerColor = activeMessageMarker?.color ?? null;
        const markerShellStyle = isActiveMarkerMessage
          ? ({
              "--conversation-active-marker-color":
                normalizeConversationMarkerColor(activeMarkerColor),
            } as CSSProperties)
          : undefined;
        // Markers are message-scoped, so all rendered message authors are
        // eligible. Nested native controls still keep their own context menu.
        const handleMarkerContextMenu = (
          event: ReactMouseEvent<HTMLDivElement>,
        ) => {
          if (!shouldOpenConversationMarkerContextMenu(event)) {
            return;
          }
          const trigger = findConversationMarkerContextMenuTrigger(
            event.currentTarget,
            event.target,
          );
          if (!trigger) {
            return;
          }
          event.preventDefault();
          openMarkerContextMenu({
            messageId: message.id,
            clientX: event.clientX,
            clientY: event.clientY,
            trigger,
          });
        };
        const openMarkerMenuFromTrigger = (
          trigger: HTMLElement,
          clientX: number,
          clientY: number,
        ) => {
          openMarkerContextMenu({
            messageId: message.id,
            clientX,
            clientY,
            trigger,
          });
        };
        const handleMarkerTriggerClick = (
          event: ReactMouseEvent<HTMLDivElement>,
        ) => {
          if (event.button !== 0) {
            return;
          }
          const trigger = findActivatableConversationMarkerContextMenuTrigger(
            event.currentTarget,
            event.target,
          );
          if (!trigger) {
            return;
          }
          event.preventDefault();
          openMarkerMenuFromTrigger(trigger, event.clientX, event.clientY);
        };
        const handleMarkerTriggerKeyDown = (
          event: ReactKeyboardEvent<HTMLDivElement>,
        ) => {
          if (
            event.key !== "Enter" &&
            event.key !== " " &&
            event.key !== "ContextMenu"
          ) {
            return;
          }
          const trigger = findActivatableConversationMarkerContextMenuTrigger(
            event.currentTarget,
            event.target,
          );
          if (!trigger) {
            return;
          }
          event.preventDefault();
          const rect = trigger.getBoundingClientRect();
          openMarkerMenuFromTrigger(trigger, rect.left, rect.bottom);
        };
        return (
          <ConversationMessageRevealShell
            className={`conversation-message-marker-shell can-open-marker-menu${isActiveMarkerMessage ? " is-active-marker" : ""}`}
            messageId={message.id}
            revealScopeKey={scrollStateKey}
            revealInCurrentCommit={messageRevealIds.has(message.id)}
            revealUserScrollGeneration={messageRevealUserScrollGeneration}
            style={markerShellStyle}
            tabIndex={-1}
            userScrollGeneration={currentUserScrollGeneration}
            onClick={handleMarkerTriggerClick}
            onContextMenu={handleMarkerContextMenu}
            onKeyDown={handleMarkerTriggerKeyDown}
          >
            <MessageMetaMarkerMenuProvider
              onResponseBoardDragStart={(event) => {
                writeResponseBoardMessageDragData(event.dataTransfer, {
                  sessionId: session.id,
                  messageId: message.id,
                });
                const messageShell = event.currentTarget.closest<HTMLElement>(
                  ".conversation-message-marker-shell",
                );
                if (messageShell) {
                  const bounds = messageShell.getBoundingClientRect();
                  event.dataTransfer.setDragImage(
                    messageShell,
                    Math.min(
                      Math.max(event.clientX - bounds.left, 0),
                      bounds.width,
                    ),
                    Math.min(
                      Math.max(event.clientY - bounds.top, 0),
                      bounds.height,
                    ),
                  );
                }
              }}
            >
              {rendered}
            </MessageMetaMarkerMenuProvider>
          </ConversationMessageRevealShell>
        );
      },
      [
        // The marker menu owns session/create/delete state internally; keep this
        // callback keyed only to the rendered card and marker lookup surfaces.
        activeMarkerId,
        activeMarkerMessageId,
        markersByMessageId,
        messageRevealIds,
        messageRevealUserScrollGeneration,
        openMarkerContextMenu,
        pendingCreatedMarkers,
        renderMessageCard,
        conversationHistoryScroll.virtualizerHandleRef,
        session.id,
        scrollStateKey,
      ],
    );

    if (
      visibleMessages.length === 0 &&
      (hasNewerHistory || pendingPrompts.length === 0) &&
      (hasNewerHistory || displayedDeliveries.size === 0) &&
      !session.sourceTrackingRecovery
    ) {
      return (
        <div
          ref={conversationPageRef}
          className={`session-conversation-page${isActive ? " is-active" : ""}`}
          hidden={!isActive}
          tabIndex={-1}
        >
          <PanelEmptyState
            title={
              isLoading ? "Connecting to backend" : "Live session is ready"
            }
            body={
              isLoading
                ? "Fetching session state from the Rust backend."
                : `Send a prompt to ${session.agent} and this tile will fill with live cards.`
            }
          />
        </div>
      );
    }

    const isConversationVirtualized =
      hasOlderHistory ||
      hasNewerHistory ||
      visibleMessages.length >= CONVERSATION_VIRTUALIZATION_MIN_MESSAGES;
    const conversationMessages = (
      <ConversationMessageList
        renderMessageCard={renderMarkedMessageCard}
        sessionId={session.id}
        messageStartIndex={conversationMessageStartIndex}
        historyBeforePx={conversationHistoryScroll.prefixHeight}
        historyAfterPx={conversationHistoryScroll.suffixHeight}
        messages={visibleMessages}
        scrollContainerRef={scrollContainerRef}
        tailFollowIntent={liveTailPinned}
        virtualizerHandleRef={
          // Marker jumps need the virtualizer handle whenever the transcript is
          // virtualized, including bounded history without any checkpoints.
          isConversationVirtualized
            ? conversationHistoryScroll.virtualizerHandleRef
            : undefined
        }
        isActive={isActive}
        onApprovalDecision={onApprovalDecision}
        onUserInputSubmit={onUserInputSubmit}
        pendingUserInputMessageIds={pendingUserInputMessageIds}
        onMcpElicitationSubmit={onMcpElicitationSubmit}
        onCodexAppRequestSubmit={onCodexAppRequestSubmit}
        conversationSearchQuery={conversationSearchQuery}
        conversationSearchMatchedItemKeys={conversationSearchMatchedItemKeys}
        conversationSearchActiveItemKey={conversationSearchActiveItemKey}
        onConversationSearchItemMount={handleConversationItemMount}
        forceVirtualized={hasOlderHistory || hasNewerHistory}
      />
    );
    // Queue state is ordinary backend state. Historical Engram flags do not
    // choose recovery controls or override canonical delivery receipts.
    const deliveryIsHistorical = (promptId: string) => {
      const disposition = deliveries.get(promptId)?.disposition;
      return disposition === "ambiguous" || disposition === "accepted" || disposition === "handingOff";
    };
    const actionableQueuedCount = hasNewerHistory ? 0 : pendingPrompts.filter(prompt => !deliveryIsHistorical(prompt.id)).length;
    const queuePaused = !session.sourceTrackingRecovery && !isTurnActive
      && Boolean(session.queuePaused) && actionableQueuedCount > 0;
    const pausedQueueCard = queuePaused ? (
      <QueuePausedIndicator agent={session.agent} preview={session.preview}
        queuedCount={actionableQueuedCount} onResume={() => onResumeSessionQueue?.(session.id)} />
    ) : null;
    const sourceTrackingRecoveryCard = session.sourceTrackingRecovery ? (
      <SourceTrackingRecoveryIndicator explanation={session.preview}
        onRecover={() => onResumeSessionQueue?.(session.id)} />
    ) : null;
    const visiblePendingIds = new Set(visiblePendingPrompts.map(prompt => prompt.id));
    const pendingPromptCards = renderablePendingPrompts
      .filter(prompt => visiblePendingIds.has(prompt.id)
        || (!hasNewerHistory && deliveryIsHistorical(prompt.id)))
      .map(prompt => {
        const delivery = deliveries.get(prompt.id);
        const historical = deliveryIsHistorical(prompt.id);
        const bodyVisible = visibleMessageIds.has(prompt.id);
        // A settled history row (accepted or unknown delivery) never runs
        // again; Dismiss only removes it from the queue. An in-flight
        // hand-off has no Dismiss: its outcome is not settled yet.
        const dismissible = historical && delivery?.disposition !== "handingOff";
        const card = historical ? (
          <PromptDeliveryRow
            label={deliveryNoticeLabel(delivery?.disposition)}
            reason={delivery?.reason ?? DEFAULT_DELIVERY_REASON}
            onDismiss={dismissible ? () => {
              for (const [key, notice] of displayedDeliveries) {
                if (notice.promptId === prompt.id) releaseDeliveryHold(key);
              }
              onCancelQueuedPrompt(session.id, prompt.id);
            } : undefined}
            searchRevealQuery={conversationSearchActiveItemKey === `pendingPrompt:${prompt.id}` ? conversationSearchQuery : null}
            promptContent={!bodyVisible ? <PendingPromptCard prompt={prompt} sessionId={session.id}
              onOpenMailbox={onOpenMailbox} searchQuery={conversationSearchQuery}
              searchHighlightTone={conversationSearchActiveItemKey === `pendingPrompt:${prompt.id}` ? "active" : "match"} /> : undefined}
          />
        ) : (
          <PendingPromptCard prompt={prompt} sessionId={session.id}
            onOpenMailbox={onOpenMailbox} onCancel={() => onCancelQueuedPrompt(session.id, prompt.id)}
            searchQuery={conversationSearchActiveItemKey === `pendingPrompt:${prompt.id}` ? conversationSearchQuery : ""}
            searchHighlightTone={conversationSearchActiveItemKey === `pendingPrompt:${prompt.id}` ? "active" : "match"} />
        );
        return bodyVisible ? <Fragment key={prompt.id}>{card}</Fragment> : (
          <MessageSlot key={prompt.id} itemKey={isActive ? `pendingPrompt:${prompt.id}` : undefined}
            isSearchMatch={conversationSearchMatchedItemKeys.has(`pendingPrompt:${prompt.id}`)}
            isSearchActive={conversationSearchActiveItemKey === `pendingPrompt:${prompt.id}`}
            onSearchItemMount={onConversationSearchItemMount}>{card}</MessageSlot>
        );
      });
    // Retained visual space describes the current outcome, without stale
    // controls. An available accepted row already occupies the delivery slot.
    const heldDeliveryCards = hasNewerHistory ? [] : [...displayedDeliveries]
      .filter(([key]) => !temporaryDeliveries.has(key))
      .map(([key, delivery]) => {
        const current = deliveries.get(delivery.promptId);
        if (current?.disposition === "accepted" &&
            pendingPrompts.some(prompt => prompt.id === delivery.promptId)) return null;
        return <PromptDeliveryRow key={key} {...clearedDeliveryNotice(delivery, current)} searchRevealQuery={null} />;
      })
      .filter(card => card !== null);
    const pendingPromptQueue =
      pendingPromptCards.length > 0 || heldDeliveryCards.length > 0 ? (
        <div className="conversation-pending-prompts">
          {/* Only the active mounted page exposes find anchors so cached hidden pages cannot hijack scroll targets. */}
          {pendingPromptCards}
          {heldDeliveryCards}
        </div>
      ) : null;
    const queuedTail = pendingPromptQueue || sourceTrackingRecoveryCard ? (
      <div className="conversation-queued-tail">
        {pendingPromptQueue}
        {pausedQueueCard}
        {sourceTrackingRecoveryCard}
      </div>
    ) : null;
    const markerNavigation = isMarkerPanelVisible ? (
      <ConversationMarkerFloatingWindow
        markers={sortedMarkers}
        activeMarkerId={activeMarkerId}
        onClose={hideMarkerPanelAndRestoreFocus}
        onJump={jumpToMarker}
        onNavigatePrevious={() => navigateMarkerByOffset(-1)}
        onNavigateNext={() => navigateMarkerByOffset(1)}
      />
    ) : null;
    const conversationContent = (
      <>
        {markerNavigation}
        <div ref={conversationHistoryScroll.contentRef} className="conversation-history-window">
          {conversationMessages}
        </div>
        <CheckpointScrollbarDots markers={visibleMarkers} messageCount={conversationMessageCount}
          scrollContainerRef={scrollContainerRef} isActive={isActive} onJump={jumpToMarker} />
        {markerContextMenuNode}
        {/* Queued content retains its identity across activity state changes. */}
        {queuedTail}
      </>
    );
    const hasIncompleteLiveTail =
      hasOlderHistory && !hasNewerHistory && visibleMessages.length > 0;
    const conversationPageClassName = `session-conversation-page${isActive ? " is-active" : ""}${hasIncompleteLiveTail ? " has-incomplete-live-tail" : ""}`;

    return (
      <MessageNavigationProvider value={messageNavigationContextValue}>
        <div
          ref={conversationPageRef}
          className={conversationPageClassName}
          hidden={!isActive}
          tabIndex={-1}
        >
          {conversationContent}
        </div>
      </MessageNavigationProvider>
    );
  },
  (previous, next) =>
    previous.renderMessageCard === next.renderMessageCard &&
    previous.session === next.session &&
    previous.deliveryNotices === next.deliveryNotices &&
    previous.liveTailPinned === next.liveTailPinned &&
    previous.onOverviewNavigateStart === next.onOverviewNavigateStart &&
    previous.scrollStateKey === next.scrollStateKey &&
    previous.scrollContainerRef === next.scrollContainerRef &&
    previous.virtualizerHandleRef === next.virtualizerHandleRef &&
    previous.isActive === next.isActive &&
    previous.isLoading === next.isLoading &&
    previous.onUserInputSubmit === next.onUserInputSubmit &&
    previous.pendingUserInputMessageIds ===
      next.pendingUserInputMessageIds &&
    previous.onMcpElicitationSubmit === next.onMcpElicitationSubmit &&
    previous.onCodexAppRequestSubmit === next.onCodexAppRequestSubmit &&
    previous.onCreateConversationMarker === next.onCreateConversationMarker &&
    previous.onDeleteConversationMarker === next.onDeleteConversationMarker &&
    previous.onOpenMailbox === next.onOpenMailbox &&
    previous.conversationSearchQuery === next.conversationSearchQuery &&
    previous.conversationSearchMatchedItemKeys ===
      next.conversationSearchMatchedItemKeys &&
    previous.conversationSearchActiveItemKey ===
      next.conversationSearchActiveItemKey &&
    previous.onConversationSearchItemMount ===
      next.onConversationSearchItemMount,
);

export function ConversationMessageList({
  historyBeforePx,
  historyAfterPx,
  renderMessageCard,
  sessionId,
  messageStartIndex,
  messages,
  scrollContainerRef,
  tailFollowIntent,
  virtualizerHandleRef,
  isActive,
  onApprovalDecision,
  onUserInputSubmit,
  pendingUserInputMessageIds,
  onMcpElicitationSubmit,
  onCodexAppRequestSubmit,
  conversationSearchQuery,
  conversationSearchMatchedItemKeys,
  conversationSearchActiveItemKey,
  onConversationSearchItemMount,
  forceVirtualized = false,
}: ConversationMessageListProps) {
  const boundUserInputSubmit = useCallback(
    (messageId: string, answers: Record<string, string[]> | null) =>
      onUserInputSubmit(sessionId, messageId, answers),
    [onUserInputSubmit, sessionId],
  );

  if (
    !forceVirtualized &&
    messages.length < CONVERSATION_VIRTUALIZATION_MIN_MESSAGES
  ) {
    return (
      <>
        {/* Only the active mounted page exposes find anchors so cached hidden pages cannot hijack scroll targets. */}
        {messages.map((message, index) => (
          <MessageSlot
            key={message.id}
            itemKey={isActive ? `message:${message.id}` : undefined}
            messageId={isActive ? message.id : undefined}
            isSearchMatch={conversationSearchMatchedItemKeys.has(
              `message:${message.id}`,
            )}
            isSearchActive={
              conversationSearchActiveItemKey === `message:${message.id}`
            }
            onSearchItemMount={onConversationSearchItemMount}
          >
            {renderMessageCard(
              message,
              isActive && index >= messages.length - 2,
              (messageId, decision) =>
                onApprovalDecision(sessionId, messageId, decision),
              boundUserInputSubmit,
              (messageId, action, content) =>
                onMcpElicitationSubmit(sessionId, messageId, action, content),
              (messageId, result) =>
                onCodexAppRequestSubmit(sessionId, messageId, result),
              pendingUserInputMessageIds.has(message.id),
            )}
          </MessageSlot>
        ))}
      </>
    );
  }

  return (
    <VirtualizedConversationMessageList
      // Keying by sessionId remounts the virtualizer on every session switch
      // so all per-session scroll-intent refs and pending timers/RAFs reset
      // cleanly via the existing unmount cleanup. Without the key, refs like
      // `pendingMountedPrependRestoreRef`, `pendingDeferredLayoutAnchorRef`,
      // `pendingProgrammaticBottomFollowUntilRef`, the idle-compaction timer,
      // and the bottom-stick state survive across sessions in the same pane -
      // letting session A's queued restore corrupt session B's scroll, or an
      // A-armed timer mutate B's mounted range with stale flags.
      key={sessionId}
      isActive={isActive}
      renderMessageCard={renderMessageCard}
      sessionId={sessionId}
      messageStartIndex={messageStartIndex}
      historyBeforePx={historyBeforePx}
      historyAfterPx={historyAfterPx}
      messages={messages}
      scrollContainerRef={scrollContainerRef}
      tailFollowIntent={tailFollowIntent}
      tailFollowIntentIsAuthoritative
      preferInitialEstimatedBottomViewport
      virtualizerHandleRef={virtualizerHandleRef}
      conversationSearchQuery={conversationSearchQuery}
      conversationSearchMatchedItemKeys={conversationSearchMatchedItemKeys}
      conversationSearchActiveItemKey={conversationSearchActiveItemKey}
      onConversationSearchItemMount={onConversationSearchItemMount}
      onApprovalDecision={onApprovalDecision}
      onUserInputSubmit={boundUserInputSubmit}
      pendingUserInputMessageIds={pendingUserInputMessageIds}
      onMcpElicitationSubmit={onMcpElicitationSubmit}
      onCodexAppRequestSubmit={onCodexAppRequestSubmit}
    />
  );
}
