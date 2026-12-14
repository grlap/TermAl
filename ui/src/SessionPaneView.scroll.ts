// Owns: message-stack scrolling, tail-follow state, and search-match scroll
// convergence for SessionPaneView.
// Does not own: pane tab rendering, active-tab selection, source-file loading,
// or transcript card rendering.
// Split from: ui/src/SessionPaneView.tsx.

import {
  startTransition,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type FocusEvent as ReactFocusEvent,
  type KeyboardEvent as ReactKeyboardEvent,
  type MouseEvent as ReactMouseEvent,
  type MutableRefObject,
  type RefObject,
  type TouchEvent as ReactTouchEvent,
  type UIEvent as ReactUIEvent,
  type WheelEvent as ReactWheelEvent,
} from "react";
import {
  buildTurnContentTransition,
  classifyTurnContentTransition,
  didLatestTurnContentChangeBeyondPromptResidency,
  type TurnContentTransition,
} from "./SessionPaneView.content-transition";
import { resolveSessionPaneResizeMeasurement } from "./SessionPaneView.resize-measurement";
import {
  buildMessageListSignature,
  canNestedScrollableConsumeWheel,
  clamp,
} from "./app-utils";
import { cancelConversationMessageEntryReveals } from "./panels/conversation-message-reveal";
import type {
  VirtualizedConversationMessageListHandle,
  VirtualizedConversationMessageListHandleRef,
} from "./panels/virtualized-conversation-types";
import {
  atReaderScrollLimit,
  classifyMountedMessageAnchorClamp,
  findMountedMessageSlotById,
  isAnchorImage,
  isOwnedReaderArrival,
  measureMountedAnchorRestore,
  messageAnchorPointWasRemoved,
  movedFromReaderPosition,
} from "./panels/virtualized-conversation-measurement";
import { useCommittedRef } from "./panels/use-committed-ref";
import { useStableEvent } from "./panels/use-stable-event";
import {
  ANCHOR_TOLERANCE_PX,
  MESSAGE_STACK_BOTTOM_REPIN_REQUEST_EVENT,
  MESSAGE_STACK_BOTTOM_FOLLOW_SCROLL_MS,
  MESSAGE_STACK_KEYBOARD_OWNERSHIP_MS,
  MESSAGE_STACK_WHEEL_OWNERSHIP_MS,
  armMessageStackFocusScrollOwnership,
  claimMessageStackNativeScrollOwnership,
  claimMessageStackPointerScrollOwnership,
  clearMessageStackVirtualizerPositionCorrection,
  clearMessageStackNativeScrollOwnership,
  consumeMessageStackVirtualizerPositionCorrection,
  isMessageStackWheelEventSuppressed,
  markMessageStackWheelEventSuppressed,
  messageStackNativeScrollOwnershipMovesTowardBottom,
  notifyMessageStackScrollWrite,
  notifyMessageStackNavigationStart,
  notifyMessageStackUserScrollIntent,
  observeMessageStackPointerOwnershipRelease,
  nativeScrollPreservesFollowAuthority,
  peekMessageStackNativeScrollOwnership,
  peekMessageStackVirtualizerPositionCorrection,
  readMessageStackNativeScrollOwnershipForEvent,
  recordMessageStackPassiveClamp,
  isMessageStackSelectionExtensionKey,
  measureMessageStackTouch,
  resolveMessageStackKeyboardScrollIntent,
  resolveMessageStackWheelRouting,
  startMessageStackTouch,
  writeMessageStackScrollTopImmediately,
  type MeasuredReaderMovement,
  type MessageStackBottomRepinRequestDetail,
  type MessageStackKeyboardScrollIntent,
  type MessageStackScrollWriteKind,
  type MessageStackTouch,
} from "./message-stack-scroll-sync";
import { isViewportGrowthBottomClamp } from "./message-stack-viewport-clamp";
import { resolvePaneScrollCommand } from "./pane-keyboard";
import type { PaneScrollPosition } from "./pane-scroll-position-migration";
import {
  resolveHasOlderSessionHistory,
  requestSessionHistoryStartPage,
  requestSessionHistoryTailPage,
} from "./session-history-demand";
import {
  captureDetachedPaneScrollPosition,
  classifyPaneReaderLanding,
  createDetachedScrollRestoreController,
  findQueuedSlot,
  observeDetachedMessageSlots,
  preserveDetachedPaneScrollAnchor,
  shortenedMessageLanding,
  type DetachedScrollRestoreController,
} from "./session-pane-detached-restore";
import { useSessionPaneBodyKeyboardOwnership } from "./session-pane-body-keyboard-ownership";
import {
  SESSION_PHYSICAL_BOTTOM_TOLERANCE_PX,
  SESSION_STICKY_BOTTOM_BAND_PX,
  resolveSettledScrollMinimumAttempts,
} from "./scroll-position";
import {
  SESSION_BOTTOM_FOLLOW_MAX_FRAME_MS,
  SESSION_BOTTOM_FOLLOW_REFERENCE_FRAME_MS,
  SESSION_BOTTOM_FOLLOW_SNAP_DISTANCE_PX,
  isFirstAgentOutputForObservedPrompt,
  resolveLatestTurnOutputState,
  resolveLatestTurnTailSignature,
  resolvePostLiveMessageFollowTransition,
  resolveSessionBottomFollowPersistedScrollTop,
  resolveSessionBottomFollowScrollTop,
  resolveSessionBottomFollowWriteScrollTop,
  type LatestTurnOutputState,
} from "./session-live-tail-follow";
import { clampScrollTopToLoadedHistory } from "./panels/message-stack-loaded-history";
import type { SessionSearchMatch } from "./session-find";
import type { Message, Session } from "./types";
import type { PaneViewMode } from "./workspace-types";

const SESSION_PAGE_SCROLL_VIEWPORT_FACTOR = 0.85;
const SESSION_PAGE_SCROLL_MINIMUM_PX = 160;
const SESSION_ARROW_SCROLL_STEP_PX = 40;
const SESSION_INPUT_MOVEMENT_EPSILON_PX = 0.25;
const SESSION_WHEEL_BURST_QUIET_MS = 48;
const SESSION_BOTTOM_FOLLOW_STABLE_MS =
  SESSION_BOTTOM_FOLLOW_REFERENCE_FRAME_MS * 2;

function resolveMessageStackInputTimestamp(
  event: Pick<Event, "timeStamp"> | null | undefined,
) {
  return typeof event?.timeStamp === "number" &&
    Number.isFinite(event.timeStamp) &&
    event.timeStamp >= 0
    ? event.timeStamp
    : performance.now();
}

type RecordedPaneScrollGeometry = {
  clientHeight: number;
  scrollHeight: number;
  scrollTop: number;
};

type PaneConversationPage = {
  key: string;
  node: HTMLElement;
  page: HTMLElement | null;
};

type PaneResizeMeasurementBaseline = PaneConversationPage & {
  contentHeight: number;
  viewportHeight: number;
};

// PaneScrollPosition deliberately stays serialization-shaped: the bottom
// sentinel and detached anchors are copied across tabs and panes. Geometry is
// only needed while that exact in-memory position owns a mounted scroll node,
// so retain it by object identity without widening the persisted contract.
const recordedPaneScrollGeometry = new WeakMap<
  PaneScrollPosition,
  RecordedPaneScrollGeometry
>();

function recordPaneScrollGeometry(
  node: HTMLElement,
  position: PaneScrollPosition,
) {
  recordedPaneScrollGeometry.set(position, {
    clientHeight: node.clientHeight,
    scrollHeight: node.scrollHeight,
    // A pending follow can persist a destination before it lands.
    scrollTop: node.scrollTop,
  });
  return position;
}

export function resolveSessionPageScrollDistance(clientHeight: number) {
  return Math.max(
    Math.round(Math.max(0, clientHeight) * SESSION_PAGE_SCROLL_VIEWPORT_FACTOR),
    SESSION_PAGE_SCROLL_MINIMUM_PX,
  );
}

export function canMoveMessageStackByDelta(
  scrollTop: number,
  scrollHeight: number,
  clientHeight: number,
  deltaY: number,
) {
  if (!Number.isFinite(deltaY) || Math.abs(deltaY) < 0.5) {
    return false;
  }

  const maxScrollTop = Math.max(scrollHeight - clientHeight, 0);
  if (maxScrollTop <= 0) {
    return false;
  }

  const currentScrollTop = clamp(scrollTop, 0, maxScrollTop);
  const nextScrollTop = clamp(currentScrollTop + deltaY, 0, maxScrollTop);
  return Math.abs(nextScrollTop - currentScrollTop) >= 0.5;
}

export function isMessageStackAtPhysicalBottom(
  scrollTop: number,
  scrollHeight: number,
  clientHeight: number,
) {
  return (
    Math.max(scrollHeight - clientHeight - scrollTop, 0) <=
    SESSION_PHYSICAL_BOTTOM_TOLERANCE_PX
  );
}

export function claimMessageStackBottomRepinAuthority(
  detail: { authorityPresent?: boolean } | undefined,
  currentScrollStateKey: string,
  authorityScrollStateKey: string,
) {
  if (currentScrollStateKey !== authorityScrollStateKey) {
    return false;
  }
  if (detail) {
    detail.authorityPresent = true;
  }
  return true;
}

type NewResponseIndicatorKind = "activity" | "response";

export function resolveNewResponseIndicatorVisibility({
  hasUnloadedNewerHistory,
  indicatorKind,
  liveTailPinned,
}: {
  hasUnloadedNewerHistory: boolean;
  indicatorKind: NewResponseIndicatorKind | null;
  liveTailPinned: boolean;
}) {
  return hasUnloadedNewerHistory || (!liveTailPinned && indicatorKind !== null);
}

type UseSessionPaneScrollStateParams = {
  activeSession: Session | null;
  activeSessionSearchMatch: SessionSearchMatch | null;
  defaultScrollToBottom: boolean;
  deferContentScrollEffects: boolean;
  hasSessionFindQuery: boolean;
  isActive: boolean;
  isSending: boolean;
  isSessionTabActive: boolean;
  onScrollToBottomRequestHandled: (token: number) => void;
  paneContentSignatures: Record<string, string>;
  paneMessageContentSignatures: Record<string, string>;
  paneRootRef: RefObject<HTMLElement | null>;
  paneScrollPositions: Record<string, PaneScrollPosition>;
  paneShouldStickToBottomRef: MutableRefObject<
    Record<string, boolean | undefined>
  >;
  paneViewMode: PaneViewMode;
  pendingScrollToBottomRequest: {
    reattach?: boolean;
    sessionId: string;
    token: number;
  } | null;
  scrollStateKey: string;
  showWaitingIndicator: boolean;
  visibleContentSignature: string;
  visibleLastMessageAuthor: Message["author"] | undefined;
  visibleMessageContentSignature: string;
};

export function useSessionPaneScrollState({
  activeSession,
  activeSessionSearchMatch,
  defaultScrollToBottom,
  deferContentScrollEffects,
  hasSessionFindQuery,
  isActive,
  isSending,
  isSessionTabActive,
  onScrollToBottomRequestHandled,
  paneContentSignatures,
  paneMessageContentSignatures,
  paneRootRef,
  paneScrollPositions,
  paneShouldStickToBottomRef,
  paneViewMode,
  pendingScrollToBottomRequest,
  scrollStateKey,
  showWaitingIndicator,
  visibleContentSignature,
  visibleLastMessageAuthor,
  visibleMessageContentSignature,
}: UseSessionPaneScrollStateParams) {
  const messageStackRef = useRef<HTMLElement | null>(null);
  const virtualizerHandleRef = useRef<VirtualizedConversationMessageListHandleRef>({ current: null }).current;
  const settledScrollToBottomCancelRef = useRef<(() => void) | null>(null);
  const settledScrollToBottomKindRef =
    useRef<MessageStackScrollWriteKind | null>(null);
  const latestTurnOutputByKeyRef = useRef<
    Record<string, LatestTurnOutputState | undefined>
  >({});
  const latestTurnTailSignatureByKeyRef = useRef<
    Record<string, string | undefined>
  >({});
  const latestMessageTailSignatureByKeyRef = useRef<
    Record<string, string | undefined>
  >({});
  const latestMessageContentSignatureByKeyRef = useRef<
    Record<string, string | undefined>
  >({});
  const latestMessagesByKeyRef = useRef<
    Record<string, readonly Message[] | undefined>
  >({});
  const latestPendingPromptIdsByKeyRef = useRef<
    Record<string, string[] | undefined>
  >({});
  const latestTurnContentTransitionByKeyRef = useRef<
    Record<string, TurnContentTransition | undefined>
  >({});
  // These per-session baselines intentionally survive scrollStateKey changes.
  // App-owned pane signatures and scroll positions survive the same A -> B -> A
  // visit, so clearing the hook-local half on B's activation would make A's
  // next resident-history trim/reveal look like live activity. The complete
  // maps are released with this hook instance when its pane is destroyed. The
  // message baseline retains immutable array references; it does not clone
  // transcript messages or build per-delta marker maps.
  const visibleContentSignatureByKeyRef = useRef<
    Record<string, string | undefined>
  >({});
  const liveFlowActiveByKeyRef = useRef<Record<string, boolean | undefined>>(
    {},
  );
  const awaitingPostLivePromptMessageIdByKeyRef = useRef<
    Record<string, string | null | undefined>
  >({});
  const renderSequenceRef = useRef(0);
  const lastPrePaintRepinRef = useRef<{
    key: string;
    render: number;
    scrollTop: number;
    targetTop: number;
  } | null>(null);
  const paneProgrammaticBottomFollowRef = useRef<{
    key: string | null;
    node: HTMLElement | null;
    until: number;
  }>({
    key: null,
    node: null,
    until: Number.NEGATIVE_INFINITY,
  });
  const cancelledBottomFollowTickRef = useRef<{
    expiresAt: number;
    key: string;
    node: HTMLElement;
  } | null>(null);
  const liveFlowActiveRef = useCommittedRef(isSending || showWaitingIndicator);
  // Both direct resize observations and child layout repin requests consume
  // this baseline. Separate baselines let the virtualizer bypass idle jitter
  // suppression, or consume a refinement before the other route can see it.
  const resizeMeasurementBaselineRef =
    useRef<PaneResizeMeasurementBaseline | null>(null);
  const resolvedConversationPageRef = useRef<PaneConversationPage | null>(null);
  const pendingConversationPageChangeRef = useRef<{
    key: string;
    node: HTMLElement;
  } | null>(null);
  const paneTailFollowDetachedByKeyRef = useRef<
    Record<string, true | undefined>
  >({});
  const detachedScrollRestoreControllerRef =
    useRef<DetachedScrollRestoreController | null>(null);
  if (detachedScrollRestoreControllerRef.current === null) {
    detachedScrollRestoreControllerRef.current =
      createDetachedScrollRestoreController();
  }
  const detachedScrollRestoreController =
    detachedScrollRestoreControllerRef.current;
  const clampedReaderRef = useRef<PaneScrollPosition["anchor"]>(undefined);
  const pendingReaderRestoreRef = useRef<{
    anchor: NonNullable<PaneScrollPosition["anchor"]>;
    key: string;
    handle: VirtualizedConversationMessageListHandle | null;
    accepted: boolean;
    fallbackTop?: number;
    navigationGeneration?: number;
    unsubscribe?: () => void;
  } | null>(null);
  const currentScrollStateKeyRef = useCommittedRef(scrollStateKey);
  const pendingStartHistoryDemandRef = useRef<{ key: string } | null>(null);
  const pendingTailHistoryDemandRef = useRef<{
    key: string;
    controller: AbortController;
  } | null>(null);
  const messageStackNavigationGenerationRef = useRef(0);
  const paneTouchRef = useRef<MessageStackTouch | null>(null);
  const messageStackWheelBurstGenerationRef = useRef(0);
  const messageStackWheelBurstRef = useRef<{
    direction: "down" | "up";
    generation: number;
    key: string;
    lastEventAt: number;
    node: HTMLElement;
    startedAt: number;
  } | null>(null);
  const supersededDownWheelBurstGenerationRef = useRef<number | null>(null);
  const pendingKeyboardUpWheelGuardRef = useRef<{
    adoptedPostKeyboardWheelBurst: boolean;
    hasPreKeyboardWheelPrelude: boolean;
    key: string;
    node: HTMLElement;
    startedAt: number;
  } | null>(null);
  const lastSuppressedDownWheelDeltaRef = useRef<number | null>(null);
  const pendingDownWheelAccelerationRef = useRef<{
    generation: number;
    magnitude: number;
  } | null>(null);
  const supersededWheelBottomTickRef = useRef<{
    expiresAt: number;
    generation: number;
    key: string;
    node: HTMLElement;
    targetTop: number;
  } | null>(null);
  const ownsBodyKeyboardScroll = useSessionPaneBodyKeyboardOwnership({
    messageStackRef,
    paneViewMode,
    scrollStateKey,
  });
  useEffect(() => {
    const node = messageStackRef.current;
    if (!node) {
      return;
    }
    return observeMessageStackPointerOwnershipRelease(node);
  }, [messageStackRef]);
  useLayoutEffect(() => {
    const node = messageStackRef.current;
    return () => {
      if (node) {
        clearMessageStackNativeScrollOwnership(node);
      }
    };
  }, [scrollStateKey, isSessionTabActive, paneViewMode]);
  const canHydrateOlderHistory = Boolean(
    activeSession &&
      resolveHasOlderSessionHistory({
        hasOlderHistory: activeSession.hasOlderHistory,
      }),
  );
  const sessionSearchItemRefsRef = useRef<Record<string, HTMLElement | null>>(
    {},
  );
  const pendingPromptSearchMountRef = useRef<{
    itemKey: string;
    scopeKey: string;
    navigationGeneration: number;
  } | null>(null);
  // Unseen tail activity is independent of the reader's FOLLOW/STAY choice.
  // Seeing the real tail clears this flag without granting follow authority.
  const [newResponseIndicatorByKey, setNewResponseIndicatorByKey] = useState<
    Record<string, NewResponseIndicatorKind | undefined>
  >({});
  const [liveTailPinnedByKey, setLiveTailPinnedByKey] = useState<
    Record<string, boolean | undefined>
  >({});
  useLayoutEffect(() => {
    renderSequenceRef.current += 1;
  });

  useEffect(() => {
    // Leaving a pane/session must not let its unresolved boundary demand block
    // a fresh request when the reader returns. Each request is also compared by
    // object identity in its completion callback, so a late old completion
    // cannot clear a newer demand for the same key.
    messageStackNavigationGenerationRef.current += 1;
    if (pendingStartHistoryDemandRef.current?.key !== scrollStateKey) {
      pendingStartHistoryDemandRef.current = null;
    }
    if (pendingTailHistoryDemandRef.current?.key !== scrollStateKey) {
      pendingTailHistoryDemandRef.current?.controller.abort();
      pendingTailHistoryDemandRef.current = null;
    }
    messageStackWheelBurstRef.current = null;
    pendingKeyboardUpWheelGuardRef.current = null;
    supersededDownWheelBurstGenerationRef.current = null;
    supersededWheelBottomTickRef.current = null;
    lastSuppressedDownWheelDeltaRef.current = null;
    pendingDownWheelAccelerationRef.current = null;
  }, [scrollStateKey]);

  function clearPendingKeyboardWheelGuard() {
    pendingKeyboardUpWheelGuardRef.current = null;
    supersededDownWheelBurstGenerationRef.current = null;
    supersededWheelBottomTickRef.current = null;
    lastSuppressedDownWheelDeltaRef.current = null;
    pendingDownWheelAccelerationRef.current = null;
  }

  function beginMessageStackManualNavigation() {
    const node = messageStackRef.current;
    const pending = pendingReaderRestoreRef.current;
    const provisional = pending?.key === scrollStateKey && !pending.accepted && pending.fallbackTop !== undefined;
    // A native track press can move the stack before React receives mousedown.
    // Read the last landing while the request still distinguishes it from
    // both the requested top and the new pointer destination.
    const origin = node && provisional ? readerMovementOrigin(node) : undefined;
    cancelDetachedMessageStackRestore();
    invalidatePendingMessageStackNavigation();
    if (node) {
      if (provisional) {
        paneScrollPositions[scrollStateKey] = origin === undefined
          ? captureRecordedDetachedPaneScrollPosition(node)
          : recordPaneScrollGeometry(node, { shouldStick: false, top: origin });
      }
      notifyMessageStackNavigationStart(node);
      clearMessageStackVirtualizerPositionCorrection(node);
    }
    return messageStackNavigationGenerationRef.current;
  }

  function invalidatePendingMessageStackNavigation() {
    // Invalidate the completion and its follow-up frame, even if the page
    // has already arrived and its demand is no longer pending.
    messageStackNavigationGenerationRef.current += 1;
    pendingStartHistoryDemandRef.current = null;
    pendingTailHistoryDemandRef.current?.controller.abort();
    pendingTailHistoryDemandRef.current = null;
  }

  // A selection can start inside a message while Home or End is waiting
  // for history. Supersede the jump on movement, keeping a click neutral.
  function supersedeNavigationOnDrag(node: HTMLElement, measured = false) {
    const owner = peekMessageStackNativeScrollOwnership(node)?.owner;
    if ((owner === "pointer" || owner === "touch") &&
        (measured || readerMovementOrigin(node, paneScrollPositions[scrollStateKey]?.top) !== undefined)) {
      invalidatePendingMessageStackNavigation();
      return true;
    }
    return false;
  }

  function recordMessageStackWheelBurst(
    node: HTMLElement,
    direction: "down" | "up",
    inputTimestamp: number,
  ) {
    const currentBurst = messageStackWheelBurstRef.current;
    const elapsedSinceLastEvent = currentBurst
      ? inputTimestamp - currentBurst.lastEventAt
      : Number.POSITIVE_INFINITY;
    const continuesCurrentBurst = Boolean(
      currentBurst &&
        currentBurst.node === node &&
        currentBurst.key === scrollStateKey &&
        currentBurst.direction === direction &&
        elapsedSinceLastEvent >= 0 &&
        elapsedSinceLastEvent <= SESSION_WHEEL_BURST_QUIET_MS,
    );
    if (continuesCurrentBurst && currentBurst) {
      currentBurst.lastEventAt = inputTimestamp;
      return currentBurst;
    }

    const nextBurst = {
      direction,
      generation: messageStackWheelBurstGenerationRef.current + 1,
      key: scrollStateKey,
      lastEventAt: inputTimestamp,
      node,
      startedAt: inputTimestamp,
    };
    messageStackWheelBurstGenerationRef.current = nextBurst.generation;
    messageStackWheelBurstRef.current = nextBurst;
    supersededDownWheelBurstGenerationRef.current = null;
    supersededWheelBottomTickRef.current = null;
    pendingDownWheelAccelerationRef.current = null;
    return nextBurst;
  }

  function updateWheelBurstAuthorityForKeyboard(
    node: HTMLElement,
    direction: "down" | "up",
    inputTimestamp = performance.now(),
  ) {
    clearMessageStackNativeScrollOwnership(node);
    if (direction === "down") {
      // A deterministic Arrow/Page delta or browser-owned Space scroll has
      // its own keyboard authority. It must not transfer that authority to a
      // downward wheel generation that a preceding ArrowUp already
      // superseded: Blink may deliver another queued or non-cancelable tick
      // after the key direction changes. Keep that wheel generation blocked
      // until its input-time quiet boundary proves a new gesture.
      return;
    }
    pendingKeyboardUpWheelGuardRef.current = {
      adoptedPostKeyboardWheelBurst: false,
      hasPreKeyboardWheelPrelude: false,
      key: scrollStateKey,
      node,
      startedAt: inputTimestamp,
    };
    lastSuppressedDownWheelDeltaRef.current = null;
    pendingDownWheelAccelerationRef.current = null;
    const currentBurst = messageStackWheelBurstRef.current;
    const elapsedSinceLastWheel = currentBurst
      ? inputTimestamp - currentBurst.lastEventAt
      : Number.POSITIVE_INFINITY;
    if (
      currentBurst?.direction !== "down" ||
      currentBurst.node !== node ||
      currentBurst.key !== scrollStateKey ||
      elapsedSinceLastWheel < 0 ||
      elapsedSinceLastWheel > SESSION_WHEEL_BURST_QUIET_MS
    ) {
      return;
    }
    pendingKeyboardUpWheelGuardRef.current.hasPreKeyboardWheelPrelude = true;
    supersededDownWheelBurstGenerationRef.current = currentBurst.generation;
  }

  function isCurrentMessageStackNavigation(
    requestedScrollStateKey: string,
    navigationGeneration: number,
  ) {
    return (
      currentScrollStateKeyRef.current === requestedScrollStateKey &&
      messageStackNavigationGenerationRef.current === navigationGeneration
    );
  }

  const savedScrollPosition = paneScrollPositions[scrollStateKey];
  const hasUnloadedNewerHistory = activeSession?.hasNewerHistory === true;
  // List callbacks and numeric retries can outlive a history window. A
  // window change must update their eligibility without replaying activation.
  const hasNewerHistoryRef = useCommittedRef(hasUnloadedNewerHistory);
  const newResponseIndicatorKind =
    newResponseIndicatorByKey[scrollStateKey] ?? null;
  const newResponseIndicatorLabel = hasUnloadedNewerHistory
    ? "Jump to latest"
    : newResponseIndicatorKind === "activity"
      ? "New activity"
      : "New response";

  function getTailFollowIntent(hasNewerHistory = hasNewerHistoryRef.current) {
    if (hasNewerHistory) {
      return false;
    }
    return (
      paneShouldStickToBottomRef.current[scrollStateKey] ??
      paneScrollPositions[scrollStateKey]?.shouldStick ??
      true
    );
  }

  function setTailFollowIntent(
    nextValue: boolean,
    options: { preserveDetachedRestore?: boolean } = {},
  ) {
    paneShouldStickToBottomRef.current[scrollStateKey] = nextValue;
    if (nextValue) {
      cancelDetachedMessageStackRestore(scrollStateKey);
      delete paneTailFollowDetachedByKeyRef.current[scrollStateKey];
    } else {
      if (!options.preserveDetachedRestore) {
        // A passive native recapture releases only the bounded numeric writer.
        // Actual navigation cancels the separate reader-identity request.
        detachedScrollRestoreController.cancel(scrollStateKey);
      }
      paneTailFollowDetachedByKeyRef.current[scrollStateKey] = true;
    }
    setLiveTailPinnedByKey((current) => {
      if (current[scrollStateKey] === nextValue) {
        return current;
      }
      return {
        ...current,
        [scrollStateKey]: nextValue,
      };
    });
  }

  // Attachment is scroll-controller intent only: it decides whether the whole
  // transcript follows the bottom. Queued cards never get separate positioning.
  const tailFollowIntent =
    liveTailPinnedByKey[scrollStateKey] ??
    savedScrollPosition?.shouldStick ??
    getTailFollowIntent(hasUnloadedNewerHistory);
  const liveTailPinned = !hasUnloadedNewerHistory && tailFollowIntent;
  // A delayed indicator-state transition must not override explicit
  // attachment. Geometry can briefly include estimated or stale virtual
  // spacer height while residency changes, but a tail-pinned pane has no
  // unseen response to advertise.
  const showNewResponseIndicator = resolveNewResponseIndicatorVisibility({
    hasUnloadedNewerHistory,
    indicatorKind: newResponseIndicatorKind,
    liveTailPinned,
  });

  function hasDetachedTailFollowAuthority() {
    return Boolean(paneTailFollowDetachedByKeyRef.current[scrollStateKey]);
  }

  function markTailFollowDetachedByUser() {
    cancelDetachedMessageStackRestore();
    // Detached authority wins over temporary near-bottom geometry until the
    // user reaches the real bottom or explicitly returns to the live tail.
    paneTailFollowDetachedByKeyRef.current[scrollStateKey] = true;
    cancelSettledScrollToBottom();
    setTailFollowIntent(false);
    const node = messageStackRef.current;
    if (node) {
      // Native keyboard scrolling is animated by Blink. Its first scroll event
      // can move only a fraction of the physical-bottom tolerance, so preserve
      // the exact pre-animation position now. The scroll handler can then
      // recognize that first upward frame as reader movement instead of
      // reattaching tail-follow and bouncing the viewport back down.
      paneScrollPositions[scrollStateKey] =
        captureRecordedDetachedPaneScrollPosition(node);
    }
  }

  function keepPaneScrollPositionPinned(node: HTMLElement) {
    paneScrollPositions[scrollStateKey] = recordPaneScrollGeometry(node, {
      top: node.scrollTop,
      shouldStick: true,
    });
  }

  function resumeFollowingAtBottom(node: HTMLElement) {
    keepPaneScrollPositionPinned(node);
    setTailFollowIntent(true);
    setNewResponseIndicator(scrollStateKey, false);
  }

  function captureDetachedMessageStackPosition() {
    const node = messageStackRef.current;
    if (!node) {
      return;
    }
    if (getTailFollowIntent()) {
      capturePointerEscape(node);
      return;
    }
    // Tab selection is the last synchronous point where the shared stack still
    // contains the outgoing session's fully reconciled mounted range. Capture
    // here rather than in effect cleanup: by cleanup time React may already
    // have reused the node for the incoming tab, losing the outgoing anchor.
    detachedScrollRestoreController.flushPendingCollapse();
    if (settleMeasuredReader(node, true)) return;
    const saved = paneScrollPositions[scrollStateKey];
    // A touch gesture can reach the live tail and switch tabs before the
    // browser delivers scroll, even after the previous restore has settled.
    if (adoptMovedReader(node, saved?.top, { captureOnly: true })) return;
    const landing = classifyPaneReaderLanding(node, saved, clampedReaderRef.current);
    if (landing === "clamped" || landing === "unchanged") return;
    if (landing === "removed") {
      adoptReachablePosition(node, { removed: saved?.anchor, captureOnly: true });
      return;
    }
    paneScrollPositions[scrollStateKey] =
      captureRecordedDetachedPaneScrollPosition(node);
  }

  function captureRecordedDetachedPaneScrollPosition(
    node: HTMLElement,
    top = node.scrollTop,
  ) {
    const pending = pendingReaderRestoreRef.current;
    return recordPaneScrollGeometry(node, captureDetachedPaneScrollPosition(
      node, top, pending?.key === scrollStateKey ? pending.anchor : undefined,
    ));
  }

  function clearLateBottomTickRejections() {
    cancelledBottomFollowTickRef.current = null;
    supersededWheelBottomTickRef.current = null;
  }

  function beginPaneProgrammaticBottomFollow() {
    const node = messageStackRef.current;
    clearLateBottomTickRejections();
    paneProgrammaticBottomFollowRef.current = {
      key: scrollStateKey,
      node,
      until: performance.now() + MESSAGE_STACK_BOTTOM_FOLLOW_SCROLL_MS,
    };
  }

  function cancelPaneProgrammaticBottomFollow(
    options: { rejectLateFrame?: boolean } = {},
  ) {
    const current = paneProgrammaticBottomFollowRef.current;
    if (
      options.rejectLateFrame === true &&
      current.key === scrollStateKey &&
      current.node !== null &&
      current.until >= performance.now()
    ) {
      cancelledBottomFollowTickRef.current = {
        expiresAt: current.until,
        key: scrollStateKey,
        node: current.node,
      };
    }
    paneProgrammaticBottomFollowRef.current = {
      key: null,
      node: null,
      until: Number.NEGATIVE_INFINITY,
    };
  }

  function isPaneProgrammaticBottomFollowActive() {
    const bottomFollow = paneProgrammaticBottomFollowRef.current;
    return (
      bottomFollow.key === scrollStateKey &&
      bottomFollow.until >= performance.now()
    );
  }

  function isSettledProgrammaticBottomFollowActive() {
    return (
      settledScrollToBottomKindRef.current === "bottom_follow" &&
      settledScrollToBottomCancelRef.current !== null
    );
  }

  function cancelDetachedMessageStackRestore(key = scrollStateKey) {
    detachedScrollRestoreController.cancel(key);
    clampedReaderRef.current = undefined;
    const pending = pendingReaderRestoreRef.current;
    if (pending?.key === key) {
      pendingReaderRestoreRef.current = null;
      pending.unsubscribe?.();
    }
  }

  useEffect(() => {
    if (paneProgrammaticBottomFollowRef.current.key !== scrollStateKey) {
      paneProgrammaticBottomFollowRef.current = {
        key: null,
        node: null,
        until: Number.NEGATIVE_INFINITY,
      };
    }
  }, [scrollStateKey]);

  useLayoutEffect(
    () => () => {
      // Live follow survives ordinary message/status commits, but never owns a
      // pane after its scroll scope changes or its tab is hidden. Keyboard
      // focus moving to another visible pane does not release ownership.
      // Keeping this cleanup separate from content effects prevents status-only
      // commits from cancelling convergence without scheduling a replacement.
      cancelSettledScrollToBottom();
      cancelPaneProgrammaticBottomFollow();
      messageStackNavigationGenerationRef.current += 1;
      pendingTailHistoryDemandRef.current?.controller.abort();
      pendingTailHistoryDemandRef.current = null;
    },
    [isSessionTabActive, paneViewMode, scrollStateKey],
  );

  useLayoutEffect(
    () => () => {
      // Losing focus to another visible pane does not invalidate this pane's
      // geometry convergence. A tab/mode/key change does: the shared DOM then
      // belongs to a different scroll scope.
      cancelDetachedMessageStackRestore(scrollStateKey);
    },
    [isSessionTabActive, paneViewMode, scrollStateKey],
  );

  function isRealTranscriptTailVisible() {
    const node = messageStackRef.current;
    if (
      !node ||
      node.clientHeight <= 0 ||
      node.closest("[hidden]") ||
      hasUnloadedNewerHistory ||
      !isSessionTabActive ||
      paneViewMode !== "session" ||
      currentScrollStateKeyRef.current !== scrollStateKey
    ) {
      return false;
    }
    const page = node.querySelector(".session-conversation-page:not([hidden])");
    if (!page && node.querySelector(".session-conversation-page")) {
      return false;
    }
    const list = (page ?? node).querySelector(".virtualized-message-list");
    // A temporary bottom spacer or activation estimate is not visible output.
    // Only measured, mounted tail content can acknowledge an unseen response.
    if (
      node.dataset.virtualizedBottomBoundaryReveal === "true" ||
      list?.matches(
        ".is-measuring-post-activation, .is-bottom-boundary-revealing",
      ) ||
      list?.lastElementChild?.classList.contains("virtualized-message-spacer")
    ) {
      return false;
    }
    return isMessageStackAtPhysicalBottom(
      node.scrollTop,
      node.scrollHeight,
      node.clientHeight,
    );
  }

  function clearSeenTailIndicator() {
    if (isRealTranscriptTailVisible()) {
      setNewResponseIndicator(scrollStateKey, false);
    }
  }

  function setNewResponseIndicator(
    key: string,
    visible: boolean,
    kind: NewResponseIndicatorKind = "response",
  ) {
    const unseen =
      visible && !(key === scrollStateKey && isRealTranscriptTailVisible());
    startTransition(() => {
      setNewResponseIndicatorByKey((current) => {
        const currentKind = current[key];
        if (
          (!unseen && currentKind === undefined) ||
          (unseen &&
            (currentKind === kind ||
              (currentKind === "response" && kind === "activity")))
        ) {
          return current;
        }

        const nextState = { ...current };
        if (unseen) {
          nextState[key] = kind;
        } else {
          delete nextState[key];
        }
        return nextState;
      });
    });
  }

  function handleConversationSearchItemMount(
    itemKey: string,
    node: HTMLElement | null,
  ) {
    if (node) {
      sessionSearchItemRefsRef.current[itemKey] = node;
      const pending = pendingPromptSearchMountRef.current;
      if (
        pending?.itemKey === itemKey &&
        pending.scopeKey === scrollStateKey &&
        hasSessionFindQuery &&
        activeSessionSearchMatch?.itemKey === itemKey &&
        isCurrentMessageStackNavigation(pending.scopeKey, pending.navigationGeneration)
      ) {
        pendingPromptSearchMountRef.current = null;
        scrollToSessionSearchMatch(node);
      }
      return;
    }

    delete sessionSearchItemRefsRef.current[itemKey];
  }

  useEffect(() => {
    if (!hasSessionFindQuery) {
      sessionSearchItemRefsRef.current = {};
    }
  }, [activeSession?.id, hasSessionFindQuery]);

  function captureResizeMeasurement(
    node: HTMLElement,
  ): PaneResizeMeasurementBaseline {
    let resolvedPage = resolvedConversationPageRef.current;
    if (resolvedPage?.key !== scrollStateKey || resolvedPage.node !== node) {
      // Resolve once on activation. Structural/visibility observations update
      // this cache; per-frame follow writes only read the already resolved page.
      resolvedPage = {
        key: scrollStateKey,
        node,
        page: node.querySelector<HTMLElement>(
          ".session-conversation-page:not([hidden]), .empty-state:not([hidden])",
        ),
      };
      resolvedConversationPageRef.current = resolvedPage;
      pendingConversationPageChangeRef.current = null;
    }
    const { page } = resolvedPage;
    return {
      key: scrollStateKey,
      node,
      page,
      contentHeight: page?.getBoundingClientRect().height ?? node.scrollHeight,
      viewportHeight: node.clientHeight,
    };
  }

  function consumeResizeMeasurement(node: HTMLElement) {
    const next = captureResizeMeasurement(node);
    const previous = resizeMeasurementBaselineRef.current;
    const pendingPageChange = pendingConversationPageChangeRef.current;
    const activePageChanged =
      pendingPageChange?.key === scrollStateKey && pendingPageChange.node === node;
    if (activePageChanged) {
      pendingConversationPageChangeRef.current = null;
    }
    // A detached anchor can move even if changes in two slots cancel out.
    const saved = paneScrollPositions[scrollStateKey];
    const paneReader = !getTailFollowIntent() &&
      (saved?.queuedAnchor || (!virtualizerHandleRef.current && saved?.anchor));
    if (paneReader || !previous || previous.key !== next.key || previous.node !== node) {
      resizeMeasurementBaselineRef.current = next;
      return true;
    }
    const measurement = resolveSessionPaneResizeMeasurement({
      activePageChanged,
      nextContentHeight: next.contentHeight,
      nextViewportHeight: next.viewportHeight,
      previousContentHeight: previous.contentHeight,
      previousViewportHeight: previous.viewportHeight,
      shouldRepinEveryMeasuredPixel:
        liveFlowActiveRef.current || isSettledProgrammaticBottomFollowActive(),
    });
    // Suppressed refinements retain the last handled baseline, not the latest
    // scrollTop (which the browser may already have clamped on a tiny shrink).
    resizeMeasurementBaselineRef.current = {
      ...next,
      contentHeight: measurement.nextContentHeightBaseline,
      viewportHeight: measurement.nextViewportHeightBaseline,
    };
    return measurement.shouldRepin;
  }

  function scrollToLatestMessage(
    behavior: ScrollBehavior,
    force = false,
    scrollKind?: MessageStackScrollWriteKind,
    options: {
      frameDurationMs?: number;
      snapBottomFollowBeforePaint?: boolean;
    } = {},
  ) {
    const node = messageStackRef.current;
    if (!node) {
      return;
    }

    // Explicit navigation and streaming writes establish a fresh measurement
    // origin; they are never themselves filtered by the idle deadband.
    resizeMeasurementBaselineRef.current = captureResizeMeasurement(node);
    const nextScrollTop = Math.max(node.scrollHeight - node.clientHeight, 0);
    const writeScrollTop =
      scrollKind === "bottom_follow"
        ? resolveSessionBottomFollowWriteScrollTop({
            currentScrollTop: node.scrollTop,
            frameDurationMs: options.frameDurationMs,
            snapBeforePaint: options.snapBottomFollowBeforePaint ?? false,
            targetScrollTop: nextScrollTop,
          })
        : nextScrollTop;
    let wroteScrollTop = false;
    if (Math.abs(node.scrollTop - writeScrollTop) > (force ? 0.5 : 1)) {
      node.scrollTo({
        top: writeScrollTop,
        behavior,
      });
      wroteScrollTop = true;
      if (scrollKind === "bottom_follow") {
        beginPaneProgrammaticBottomFollow();
      } else if (scrollKind) {
        cancelPaneProgrammaticBottomFollow();
      }
      notifyMessageStackScrollWrite(node, {
        scrollKind,
      });
    }
    if (
      !wroteScrollTop &&
      scrollKind === "bottom_follow" &&
      options.snapBottomFollowBeforePaint
    ) {
      // A height collapse can make the browser clamp `scrollTop` before this
      // layout effect reads it. There is then no numeric write to emit, but the
      // virtualizer still needs a synchronous bottom-follow notification so it
      // mounts the final page instead of painting a stale spacer-only range.
      beginPaneProgrammaticBottomFollow();
      notifyMessageStackScrollWrite(node, {
        scrollKind,
      });
    }
    setTailFollowIntent(true);
    paneScrollPositions[scrollStateKey] = recordPaneScrollGeometry(node, {
      // Auto writes can be read back synchronously after native clamping.
      // Smooth writes cannot, so preserve the owned destination until their
      // scroll events publish settled geometry instead of saving the stale
      // pre-animation position.
      top: resolveSessionBottomFollowPersistedScrollTop({
        behavior,
        observedScrollTop: node.scrollTop,
        writeScrollTop,
        wroteScrollTop,
      }),
      shouldStick: true,
    });
    setNewResponseIndicator(scrollStateKey, false);
  }

  function repinAttachedLiveContentBeforePaint() {
    const node = messageStackRef.current;
    if (!node) {
      return;
    }
    const currentRender = renderSequenceRef.current;
    const targetTop = Math.max(node.scrollHeight - node.clientHeight, 0);
    const lastRepin = lastPrePaintRepinRef.current;
    if (
      lastRepin?.key === scrollStateKey &&
      lastRepin.render === currentRender &&
      Math.abs(lastRepin.targetTop - targetTop) <= 0.5 &&
      Math.abs(lastRepin.scrollTop - node.scrollTop) <= 0.5
    ) {
      return;
    }
    // Attached content growth is not navigation. Keep the entire transcript
    // in one coordinate system and correct its real bottom in the same commit
    // that mounted or measured the growth. A velocity-bounded rAF follow here
    // would expose one or more painted frames with the transcript tail displaced.
    cancelSettledScrollToBottom();
    scrollToLatestMessage("auto", true, "bottom_follow", {
      snapBottomFollowBeforePaint: true,
    });
    lastPrePaintRepinRef.current = {
      key: scrollStateKey,
      render: currentRender,
      scrollTop: node.scrollTop,
      targetTop: Math.max(node.scrollHeight - node.clientHeight, 0),
    };
  }

  function scrollVirtualizedMessageStackToBottom(
    node: HTMLElement,
    options: {
      scrollKind?: Extract<
        MessageStackScrollWriteKind,
        "bottom_boundary" | "bottom_pin"
      >;
      scrollSource?: "programmatic" | "user";
    } = {},
  ) {
    if (!node.querySelector(".virtualized-message-list")) {
      return false;
    }

    resizeMeasurementBaselineRef.current = captureResizeMeasurement(node);
    const nextScrollTop = Math.max(node.scrollHeight - node.clientHeight, 0);
    if (Math.abs(node.scrollTop - nextScrollTop) > 0.5) {
      writeMessageStackScrollTopImmediately(node, nextScrollTop);
    }
    setTailFollowIntent(true);
    paneScrollPositions[scrollStateKey] = recordPaneScrollGeometry(node, {
      top: Number.MAX_SAFE_INTEGER,
      shouldStick: true,
    });
    setNewResponseIndicator(scrollStateKey, false);
    notifyMessageStackScrollWrite(node, {
      scrollKind: options.scrollKind ?? "bottom_pin",
      scrollSource: options.scrollSource,
    });
    // A synchronous pane listener may persist the reachable numeric bottom;
    // retain the sentinel after every consumer has reconciled so later growth
    // still resolves against the current physical tail.
    paneScrollPositions[scrollStateKey] = recordPaneScrollGeometry(node, {
      top: Number.MAX_SAFE_INTEGER,
      shouldStick: true,
    });
    setNewResponseIndicator(scrollStateKey, false);
    return true;
  }

  useLayoutEffect(() => {
    const node = messageStackRef.current;
    if (!node || !isSessionTabActive || paneViewMode !== "session") {
      return;
    }

    if (
      resizeMeasurementBaselineRef.current?.key !== scrollStateKey ||
      resizeMeasurementBaselineRef.current.node !== node
    ) {
      resizeMeasurementBaselineRef.current = captureResizeMeasurement(node);
    }

    // Every visible selected session tab owns its transcript's layout authority,
    // even when another pane has keyboard focus. Composer/page measurement may
    // need an immediate, same-task correction before paint in that non-focused
    // pane. Hidden tabs still have no listener, and this handler rejects the
    // request once explicit tail-follow intent has been released by navigation.
    const handleBottomRepinRequest = (event: Event) => {
      const detail =
        event instanceof CustomEvent
          ? (event.detail as
              Partial<MessageStackBottomRepinRequestDetail> | undefined)
          : undefined;
      if (
        !claimMessageStackBottomRepinAuthority(
          detail,
          currentScrollStateKeyRef.current,
          scrollStateKey,
        )
      ) {
        return;
      }
      if (!reconcileTailFollowBeforeRepin()) {
        clearSeenTailIndicator();
        return;
      }
      if (
        !liveFlowActiveRef.current &&
        !isSettledProgrammaticBottomFollowActive() &&
        !consumeResizeMeasurement(node)
      ) {
        // Claiming authority still suppresses the virtualizer fallback writer.
        // Only measurement noise is ignored; FOLLOW remains explicit intent.
        clearSeenTailIndicator();
        return;
      }
      // Layout requests during live flow belong to the same pre-paint append
      // authority as message commits. This includes Markdown height collapse,
      // composer growth, and command cards gaining measured height.
      if (
        detail?.beforePaint ||
        liveFlowActiveRef.current ||
        isSettledProgrammaticBottomFollowActive()
      ) {
        repinAttachedLiveContentBeforePaint();
        return;
      }
      scrollToLatestMessage("auto", true);
    };

    const stopObservingLandings = detachedScrollRestoreController.observeReaderLandings(node, {
      isDetached: () => currentScrollStateKeyRef.current === scrollStateKey && !getTailFollowIntent(),
      navigationGeneration: () => messageStackNavigationGenerationRef.current,
      onScrollCapture: () => {
        supersedeNavigationOnDrag(node);
        settleMeasuredReader(node, false);
      },
      onPointerRelease: () => {
        if (currentScrollStateKeyRef.current !== scrollStateKey) return;
        if (getTailFollowIntent()) {
          capturePointerEscape(node);
          return;
        }
        const owner = peekMessageStackNativeScrollOwnership(node)?.owner;
        if (owner !== "pointer" && owner !== "touch") return;
        // A restore write would cancel the history seek for this gesture.
        if (adoptMeasuredLanding(node, "release")) return;
        if (supersedeNavigationOnDrag(node)) {
          adoptMovedReader(node, paneScrollPositions[scrollStateKey]?.top, { captureOnly: true });
          if (!getTailFollowIntent()) recordPointerLanding(node, "moved");
        } else {
          recordPointerLanding(node, "stationary");
        }
      },
      onBeforePointer: () => {
        if (currentScrollStateKeyRef.current !== scrollStateKey) return;
        if (getTailFollowIntent()) {
          // Measure the new gesture from the press, even if a correction
          // made before it still awaits its native scroll event.
          clearMessageStackVirtualizerPositionCorrection(node);
          keepPaneScrollPositionPinned(node);
          return;
        }
        if (adoptMeasuredLanding(node, "press")) return;
        if (!adoptMovedReader(node, paneScrollPositions[scrollStateKey]?.top)) recordPointerLanding(node, "stationary");
      },
      onMeasured: (landing) => {
        if (landing.state === "moved" || landing.state === "arrival" ||
            (landing.state === "prefix" && landing.movement)) {
          supersedeNavigationOnDrag(node, true);
        }
        if (landing.state === "arrival") {
          landing.accepted = followOwnedArrival(node, landing.deltaPx, "measured");
          return;
        }
        if (landing.state === "prefix" && landing.movement) {
          settleMeasuredReader(node, false, landing.movement);
          return;
        }
        const pending = pendingReaderRestoreRef.current;
        const waiting = pending?.key === scrollStateKey && !pending.accepted;
        const saved = paneScrollPositions[scrollStateKey];
        const previousTop = waiting ? pending.fallbackTop : saved?.top;
        if (waiting && landing.state !== "moved" && landing.state !== "removed") {
          // The history hook or list has placed the temporary rows. Retire
          // only the absolute retry, keeping the missing message subscribed.
          detachedScrollRestoreController.cancel(scrollStateKey);
          pending.fallbackTop = node.scrollTop;
        }
        if (landing.state === "prefix") {
          // Keep the actual landing even if input retires the correction
          // before scroll. Only motion preceding the estimate is reader input.
          const delta = previousTop === undefined ? 0 : landing.previousTop - previousTop;
          if (delta > 0 || (delta < 0 && !atReaderScrollLimit(node))) {
            supersedeNavigationOnDrag(node, true);
            if (!followOwnedArrival(node, delta)) {
              cancelDetachedMessageStackRestore();
              paneScrollPositions[scrollStateKey] = captureRecordedDetachedPaneScrollPosition(node);
            }
          } else if (!waiting) {
            paneScrollPositions[scrollStateKey] = recordPaneScrollGeometry(
              node, preserveDetachedPaneScrollAnchor(saved, node.scrollTop),
            );
          }
          return;
        }
        if (landing.state === "moved") {
          // A layout correction can clamp a reader to the end. Only the
          // reader's own arrival can resume follow.
          if (landing.unmeasuredDeltaPx === undefined || !followOwnedArrival(node, landing.unmeasuredDeltaPx)) {
            cancelDetachedMessageStackRestore();
            paneScrollPositions[scrollStateKey] = recordPaneScrollGeometry(node, {
              anchor: landing.anchor ?? undefined, shouldStick: false, top: node.scrollTop,
            });
          }
          return;
        }
        const { anchor, state } = landing;
        // A temporary history window can settle before the requested row
        // arrives. Its own measured reader cannot replace the missing one.
        if (waiting && pending.anchor.messageId !== anchor.messageId) return;
        if (state === "removed") {
          if (saved?.anchor?.messageId === anchor.messageId) {
            adoptReachablePosition(node, { removed: saved.anchor });
          }
          return;
        }
        // The list can jump within one message and correct its layout before
        // either scroll event arrives. Store the offset and landing together.
        const point = pending?.key === scrollStateKey && pending.anchor.messageId === anchor.messageId &&
          pending.anchor.viewportOffsetPx === anchor.viewportOffsetPx ? pending.anchor : anchor;
        clampedReaderRef.current = state === "limited" ? point : undefined;
        paneScrollPositions[scrollStateKey] = recordPaneScrollGeometry(node, {
          anchor: point, shouldStick: false, top: node.scrollTop,
        });
      },
      onCollapse: () => adoptReachablePosition(node),
    });
    // Image dimensions can settle before load/error, without a final resize.
    // Virtualized slots republish their own layout on the same events.
    const handleImageSettled = (event: Event) => {
      const pending = pendingReaderRestoreRef.current;
      if (!virtualizerHandleRef.current && pending?.key === scrollStateKey &&
          isAnchorImage(event.target, pending.anchor)) {
        retryDetachedReaderRestore(pending);
      }
    };
    node.addEventListener("load", handleImageSettled, true);
    node.addEventListener("error", handleImageSettled, true);
    node.addEventListener(
      MESSAGE_STACK_BOTTOM_REPIN_REQUEST_EVENT,
      handleBottomRepinRequest,
    );
    return () => {
      stopObservingLandings();
      node.removeEventListener("load", handleImageSettled, true);
      node.removeEventListener("error", handleImageSettled, true);
      node.removeEventListener(
        MESSAGE_STACK_BOTTOM_REPIN_REQUEST_EVENT,
        handleBottomRepinRequest,
      );
    };
  }, [
    activeSession?.id,
    hasUnloadedNewerHistory,
    // Activation resets the programmatic-bottom-follow latch read by this
    // handler. Re-register after that lifecycle edge so the listener and its
    // captured scroll callbacks share the current activation epoch.
    isActive,
    isSessionTabActive,
    paneViewMode,
    scrollStateKey,
  ]);

  useLayoutEffect(() => {
    const node = messageStackRef.current;
    const ResizeObserverCtor = globalThis.ResizeObserver;
    // Every visible selected tab owns its layout, not just the focused pane.
    // Short transcripts have no virtualizer to repin late card/image growth.
    // The callback reads follow/flow latches through refs, so a focus edge
    // needs no observer re-registration to refresh captured activation state.
    if (
      !node ||
      typeof ResizeObserverCtor !== "function" ||
      hasUnloadedNewerHistory ||
      !isSessionTabActive ||
      paneViewMode !== "session"
    ) {
      return;
    }

    let conversationPage: HTMLElement | null = null;
    let resizeObserver: ResizeObserver;
    let pageVisibilityObserver: MutationObserver | null = null;
    let stopObservingSlots: (() => void) | undefined;

    const bindActiveConversationPage = () => {
      const nextConversationPage = node.querySelector(
        ".session-conversation-page:not([hidden]), .empty-state:not([hidden])",
      );
      const nextPage =
        nextConversationPage instanceof HTMLElement
          ? nextConversationPage
          : null;
      const previousPage = resolvedConversationPageRef.current;
      if (
        previousPage?.key === scrollStateKey &&
        previousPage.node === node &&
        previousPage.page !== nextPage
      ) {
        // Page identity is an observed structural edge, not a height baseline.
        // A synchronous layout write may refresh that baseline before this
        // delivery; retain the edge until one measurement consumes it.
        pendingConversationPageChangeRef.current = { key: scrollStateKey, node };
      }
      resolvedConversationPageRef.current = { key: scrollStateKey, node, page: nextPage };
      if (nextPage === conversationPage) {
        return false;
      }
      if (conversationPage) {
        resizeObserver.unobserve(conversationPage);
      }
      stopObservingSlots?.();
      stopObservingSlots = undefined;
      pageVisibilityObserver?.disconnect();
      conversationPage = nextPage;
      if (conversationPage) {
        resizeObserver.observe(conversationPage);
        if (!liveTailPinned && !virtualizerHandleRef.current) {
          stopObservingSlots = observeDetachedMessageSlots(node, conversationPage, resizeObserver);
        }
        pageVisibilityObserver?.observe(conversationPage, {
          attributeFilter: ["hidden"],
          attributes: true,
        });
      }
      return true;
    };

    const repinAfterRelevantResize = () => {
      if (currentScrollStateKeyRef.current !== scrollStateKey) {
        return;
      }
      detachedScrollRestoreController.flushPendingCollapse();
      bindActiveConversationPage();
      // The queued cards sit outside the measured list. Even a small change
      // can make a clamped offset reachable without resizing a message.
      if (!reconcileTailFollowBeforeRepin() && !adoptMeasuredLanding(node, "resize")) {
        virtualizerHandleRef.current?.retryClampedAnchor?.();
      }
      const shouldRepinEveryMeasuredPixel =
        liveFlowActiveRef.current || isSettledProgrammaticBottomFollowActive();
      // Mermaid and other asynchronously measured cards can alternate by a
      // pixel or two while idle. Ignore that harmless jitter, but retain the
      // sub-pixel sensitivity needed while output is actively streaming.
      if (!consumeResizeMeasurement(node)) {
        clearSeenTailIndicator();
        return;
      }
      if (!getTailFollowIntent()) {
        const saved = paneScrollPositions[scrollStateKey];
        if (saved?.queuedAnchor || (saved?.anchor && !node.querySelector(".virtualized-message-list"))) {
          // Ordinary rows and queued prompts outside the virtualized window
          // share the pane's mounted-slot correction for late measurements.
          restoreMountedDetachedMessageAnchor(node, saved);
        }
        clearSeenTailIndicator();
        return;
      }
      // ResizeObserver runs before paint. During attached live flow every
      // measured growth or collapse must converge here; deferring growth to a
      // smooth animation frame makes the transcript tail visibly jump first.
      if (shouldRepinEveryMeasuredPixel) {
        repinAttachedLiveContentBeforePaint();
        return;
      }
      // ResizeObserver callbacks run before paint. Correct synchronously through
      // the pane's single authority so a pinned user never sees the old top
      // followed by a second-frame snap to the new bottom.
      scrollToLatestMessage("auto", true);
    };

    resizeObserver = new ResizeObserverCtor(() => repinAfterRelevantResize());

    const MutationObserverCtor = globalThis.MutationObserver;
    const rootChildObserver =
      typeof MutationObserverCtor === "function"
        ? new MutationObserverCtor(() => repinAfterRelevantResize())
        : null;
    pageVisibilityObserver =
      typeof MutationObserverCtor === "function"
        ? new MutationObserverCtor(() => repinAfterRelevantResize())
        : null;
    bindActiveConversationPage();

    // A composer resize can clamp an ordinary row or a queued prompt
    // without resizing the page. The reader may enter the queue later,
    // without changing the virtualizer or the pane's follow state.
    if (!liveTailPinned) {
      resizeObserver.observe(node);
    }
    const paneFrame = paneRootRef.current;
    if (paneFrame && paneFrame !== node) {
      resizeObserver.observe(paneFrame);
    }

    // Page replacement is structural: the active conversation page is a direct
    // message-stack child. Observe only that boundary plus the current page's
    // `hidden` attribute. A subtree observer runs for every streamed text-node
    // mutation and turns token delivery into repeated synchronous layout reads.
    rootChildObserver?.observe(node, {
      childList: true,
    });
    const handleWindowResize = () => repinAfterRelevantResize();
    window.addEventListener("resize", handleWindowResize);

    return () => {
      stopObservingSlots?.();
      resizeObserver.disconnect();
      rootChildObserver?.disconnect();
      pageVisibilityObserver?.disconnect();
      window.removeEventListener("resize", handleWindowResize);
    };
  }, [
    activeSession?.id,
    hasUnloadedNewerHistory,
    isSending,
    isSessionTabActive,
    liveTailPinned,
    paneViewMode,
    scrollStateKey,
    showWaitingIndicator,
  ]);

  useLayoutEffect(() => {
    const messages = activeSession?.messages ?? [];
    const currentLiveFlowActive = liveFlowActiveRef.current;
    const previousLiveFlowActive =
      liveFlowActiveByKeyRef.current[scrollStateKey] ?? false;
    liveFlowActiveByKeyRef.current[scrollStateKey] = currentLiveFlowActive;
    const previousVisibleContentSignature =
      visibleContentSignatureByKeyRef.current[scrollStateKey];
    visibleContentSignatureByKeyRef.current[scrollStateKey] =
      visibleContentSignature;
    const currentTurnOutput = resolveLatestTurnOutputState(messages);
    const previousTurnOutput = latestTurnOutputByKeyRef.current[scrollStateKey];
    latestTurnOutputByKeyRef.current[scrollStateKey] = currentTurnOutput;
    const currentTurnTailSignature = resolveLatestTurnTailSignature(messages);
    const previousTurnTailSignature =
      latestTurnTailSignatureByKeyRef.current[scrollStateKey];
    latestTurnTailSignatureByKeyRef.current[scrollStateKey] =
      currentTurnTailSignature;
    const tailMessage = messages[messages.length - 1];
    const currentMessageTailSignature = buildMessageListSignature(
      tailMessage ? [tailMessage] : [],
    );
    const previousMessageTailSignature =
      latestMessageTailSignatureByKeyRef.current[scrollStateKey];
    latestMessageTailSignatureByKeyRef.current[scrollStateKey] =
      currentMessageTailSignature;
    const previousMessageContentSignature =
      latestMessageContentSignatureByKeyRef.current[scrollStateKey];
    latestMessageContentSignatureByKeyRef.current[scrollStateKey] =
      visibleMessageContentSignature;
    const previousMessages = latestMessagesByKeyRef.current[scrollStateKey];
    latestMessagesByKeyRef.current[scrollStateKey] = messages;
    const currentPendingPromptIds = (activeSession?.pendingPrompts ?? [])
      .filter((prompt) => !prompt.localOnly)
      .map((prompt) => prompt.id);
    const previousPendingPromptIds =
      latestPendingPromptIdsByKeyRef.current[scrollStateKey];
    latestPendingPromptIdsByKeyRef.current[scrollStateKey] =
      currentPendingPromptIds;
    const latestTurnChanged =
      previousTurnTailSignature !== undefined &&
      previousTurnTailSignature !== currentTurnTailSignature;
    const promptResidencyChanged =
      previousTurnOutput !== undefined &&
      previousTurnOutput.promptMessageId !==
        currentTurnOutput.promptMessageId &&
      (previousTurnOutput.promptMessageId === null ||
        currentTurnOutput.promptMessageId === null);
    latestTurnContentTransitionByKeyRef.current[scrollStateKey] =
      buildTurnContentTransition({
        lastConsumedMessageContentSignature:
          paneMessageContentSignatures[scrollStateKey],
        latestTurnChangedBeyondPromptResidency:
          didLatestTurnContentChangeBeyondPromptResidency({
            currentMessages: messages,
            currentPromptMessageId: currentTurnOutput.promptMessageId,
            latestTurnChanged,
            previousMessages,
            previousPromptMessageId: previousTurnOutput?.promptMessageId,
            promptResidencyChanged,
          }),
        pendingPromptsAdvanced:
          previousPendingPromptIds !== undefined &&
          currentPendingPromptIds.some(
            (promptId) => !previousPendingPromptIds.includes(promptId),
          ),
        tailMessageChanged:
          previousMessageTailSignature !== undefined &&
          previousMessageTailSignature !== currentMessageTailSignature,
        previousMessageContentSignature,
        previousTransition:
          latestTurnContentTransitionByKeyRef.current[scrollStateKey],
        toMessageContentSignature: visibleMessageContentSignature,
      });

    const postLiveMessageTransition = resolvePostLiveMessageFollowTransition({
      awaitingPromptMessageId:
        awaitingPostLivePromptMessageIdByKeyRef.current[scrollStateKey],
      currentLiveFlowActive,
      currentPromptMessageId: currentTurnOutput.promptMessageId,
      latestTurnContentChanged:
        previousTurnTailSignature !== undefined &&
        previousTurnTailSignature !== currentTurnTailSignature,
      previousLiveFlowActive,
    });
    if (
      postLiveMessageTransition.awaitingPostLivePromptMessageId !== undefined
    ) {
      awaitingPostLivePromptMessageIdByKeyRef.current[scrollStateKey] =
        postLiveMessageTransition.awaitingPostLivePromptMessageId;
    } else {
      delete awaitingPostLivePromptMessageIdByKeyRef.current[scrollStateKey];
    }

    const receivedFirstOutputForPrompt = isFirstAgentOutputForObservedPrompt(
      previousTurnOutput,
      currentTurnOutput,
    );
    const changedLiveContent =
      previousVisibleContentSignature !== undefined &&
      previousVisibleContentSignature !== visibleContentSignature &&
      (currentLiveFlowActive ||
        postLiveMessageTransition.shouldFollowPostLiveMessage ||
        receivedFirstOutputForPrompt);
    if (
      (!receivedFirstOutputForPrompt && !changedLiveContent) ||
      hasUnloadedNewerHistory ||
      !isSessionTabActive ||
      paneViewMode !== "session" ||
      !reconcileTailFollowBeforeRepin()
    ) {
      return;
    }

    // Attached appends are synchronized in this layout effect. The committed
    // tree and its real bottom therefore reach paint together; smooth follow
    // is reserved for explicit navigation and reattachment, not streaming.
    // Turn status and the final assistant message can arrive in separate SSE
    // commits. The per-key latch survives a status-only idle commit, but stays
    // bound to that turn's prompt identity. A later prompt clears it without
    // following, while the matching final message still receives pre-paint
    // synchronization even when earlier command/progress output means this is
    // not first output.
    // A browser clamp can make a live reparse require no numeric write. The
    // snap helper still notifies the virtualizer synchronously in that case.
    repinAttachedLiveContentBeforePaint();
  }, [
    activeSession?.messages,
    activeSession?.pendingPrompts,
    hasUnloadedNewerHistory,
    isSessionTabActive,
    paneViewMode,
    scrollStateKey,
    isSending,
    showWaitingIndicator,
    visibleContentSignature,
    visibleMessageContentSignature,
  ]);

  function followVisibleTailFromDownwardInput(deltaY: number) {
    if (
      Number.isFinite(deltaY) &&
      deltaY >= 0.5 &&
      !getTailFollowIntent() &&
      isRealTranscriptTailVisible()
    ) {
      // Reuse explicit boundary navigation so the pane and virtualizer receive
      // the same authority change, even though this gesture cannot move pixels.
      scrollMessageStackToBoundary("bottom");
    }
  }

  function scrollMessageStackByDelta(
    deltaY: number,
    options: {
      keyboardDirection?: "down" | "up";
      keyboardInputTimestamp?: number;
      scrollKind?: MessageStackScrollWriteKind;
      userInitiated?: boolean;
    } = {},
  ) {
    const node = messageStackRef.current;
    if (!node) {
      return;
    }

    clearLateBottomTickRejections();
    if (options.keyboardDirection) {
      updateWheelBurstAuthorityForKeyboard(
        node,
        options.keyboardDirection,
        options.keyboardInputTimestamp,
      );
    }

    beginMessageStackManualNavigation();

    // Arrow/Page controls and normalized wheel/touch paths are explicit navigation.
    // They must take authority before any write, including when a retained
    // detached-restore frame has already been dequeued by the browser.
    cancelDetachedMessageStackRestore(scrollStateKey);

    if (
      !canMoveMessageStackByDelta(
        node.scrollTop,
        node.scrollHeight,
        node.clientHeight,
        deltaY,
      )
    ) {
      if (options.userInitiated) {
        followVisibleTailFromDownwardInput(deltaY);
      }
      return;
    }

    cancelConversationMessageEntryReveals(node);

    const maxScrollTop = Math.max(node.scrollHeight - node.clientHeight, 0);
    const nextScrollTop = clampScrollTopToLoadedHistory(
      node,
      clamp(node.scrollTop + deltaY, 0, maxScrollTop),
    );
    if (Math.abs(nextScrollTop - node.scrollTop) < 0.5) {
      // At the edge of loaded messages: wait there while the next page loads.
      return;
    }
    const reachesBottomFromDownwardInput = deltaY > 0 &&
      isMessageStackAtPhysicalBottom(
        nextScrollTop,
        node.scrollHeight,
        node.clientHeight,
      );
    if (!reachesBottomFromDownwardInput) {
      // This is the shared first-write path for app-owned Arrow/Page input and
      // native wheel/trackpad input. React's delegated wheel handler observes
      // the native listener only after it has called preventDefault(), so
      // transfer scroll authority here before the first write. All transcript
      // content shares one coordinate system. Upward input detaches even when
      // it ends inside the physical-bottom tolerance. Only a downward arrival
      // at the bottom may reattach; tolerance alone does not express that intent.
      markTailFollowDetachedByUser();
    }
    cancelPaneProgrammaticBottomFollow({ rejectLateFrame: deltaY < 0 });
    // A pane-owned Arrow/Page or wheel delta must also abort any native smooth
    // bottom-follow animation already running in Blink. The old stale
    // prepend restore used to cancel that animation as an accidental side
    // effect; generation-based stale-restore rejection correctly performs no
    // DOM write, so ownership transfer must be explicit at the input writer.
    writeMessageStackScrollTopImmediately(node, nextScrollTop);
    notifyMessageStackScrollWrite(node, {
      scrollKind: options.scrollKind,
      scrollSource: "user",
    });
    paneScrollPositions[scrollStateKey] = reachesBottomFromDownwardInput
      ? recordPaneScrollGeometry(node, {
          top: node.scrollTop,
          shouldStick: true,
        })
      : captureRecordedDetachedPaneScrollPosition(node);
    if (reachesBottomFromDownwardInput) {
      setTailFollowIntent(true);
      setNewResponseIndicator(scrollStateKey, false);
    }
  }

  function followLatestMessageForPromptSend() {
    // A historical window may retain stale bottom-follow state from an older
    // residency snapshot. Never interpret that as permission to follow the
    // bottom of the loaded slice: keep the viewport stable and let the
    // explicit Jump to latest action request the real tail pages.
    if (hasUnloadedNewerHistory) {
      setNewResponseIndicator(scrollStateKey, true, "activity");
      return undefined;
    }
    if (!reconcileTailFollowBeforeRepin()) {
      return undefined;
    }
    repinAttachedLiveContentBeforePaint();
    // The prompt send can commit before the composer collapses or the pending
    // prompt cards finish changing transcript geometry. Keep one
    // bounded follow alive across those later frames; explicit reader input
    // clears tail intent and the controller's ownership guard stops it before
    // another write can pull a detached viewport back to the tail.
    return scheduleSettledScrollToBottom("auto", {
      maxAttempts: 60,
      minAttempts: 4,
      scrollKind: "bottom_follow",
    });
  }

  function scrollMessageStackByPage(
    direction: -1 | 1,
    keyboardInputTimestamp?: number,
  ) {
    const node = messageStackRef.current;
    if (!node) {
      return;
    }

    scrollMessageStackByDelta(
      resolveSessionPageScrollDistance(node.clientHeight) * direction,
      {
        keyboardDirection: direction < 0 ? "up" : "down",
        keyboardInputTimestamp,
        scrollKind: "page_jump",
        userInitiated: true,
      },
    );
  }

  function scrollSessionMessageStackByPageJump(
    direction: -1 | 1,
    keyboardInputTimestamp?: number,
  ) {
    scrollMessageStackByPage(direction, keyboardInputTimestamp);
  }

  function scrollMessageStackToBoundary(
    boundary: "top" | "bottom",
    keyboardInputTimestamp?: number,
  ) {
    const canRequestTranscriptBoundaryHistory =
      isSessionTabActive && paneViewMode === "session";
    const scheduleBoundary = (generation: number, apply: () => void) => {
      if (!isCurrentMessageStackNavigation(scrollStateKey, generation)) return;
      requestAnimationFrame(() => {
        if (!isCurrentMessageStackNavigation(scrollStateKey, generation)) return;
        // A held selection can move in this frame before scroll delivery.
        const node = messageStackRef.current;
        if (node && supersedeNavigationOnDrag(node)) return;
        apply();
      });
    };
    const currentNode = messageStackRef.current;
    if (currentNode) {
      clearLateBottomTickRejections();
      updateWheelBurstAuthorityForKeyboard(
        currentNode,
        boundary === "top" ? "up" : "down",
        keyboardInputTimestamp,
      );
      if (boundary === "top") {
        cancelPaneProgrammaticBottomFollow({ rejectLateFrame: true });
      }
      cancelConversationMessageEntryReveals(currentNode);
    }
    if (boundary === "bottom") {
      const applyBottomBoundary = () => {
        // Explicit navigation owns the viewport before it emits any scroll
        // write. A synchronous virtualizer reconciliation must not observe an
        // older detached-restore controller and replay its saved target.
        cancelDetachedMessageStackRestore(scrollStateKey);
        cancelSettledScrollToBottom();
        cancelPaneProgrammaticBottomFollow();
        const node = messageStackRef.current;
        if (node) {
          setTailFollowIntent(true);
          if (
            !scrollVirtualizedMessageStackToBottom(node, {
              scrollKind: "bottom_boundary",
              scrollSource: "user",
            })
          ) {
            scrollToLatestMessage("auto", true, "seek");
          }
        }
      };
      if (
        canRequestTranscriptBoundaryHistory &&
        hasUnloadedNewerHistory &&
        activeSession
      ) {
        if (pendingTailHistoryDemandRef.current?.key === scrollStateKey) {
          return;
        }
        const navigationGeneration = beginMessageStackManualNavigation();
        setTailFollowIntent(false);
        setNewResponseIndicator(scrollStateKey, true);
        const requestedScrollStateKey = scrollStateKey;
        const demand = {
          key: requestedScrollStateKey,
          controller: new AbortController(),
        };
        pendingTailHistoryDemandRef.current = demand;
        void requestSessionHistoryTailPage(activeSession.id, {
          signal: demand.controller.signal,
          retryOnRecovery: true,
        }).then((applied) => {
          if (pendingTailHistoryDemandRef.current === demand) {
            pendingTailHistoryDemandRef.current = null;
          }
          if (applied) scheduleBoundary(navigationGeneration, applyBottomBoundary);
        });
        return;
      }
      beginMessageStackManualNavigation();
      applyBottomBoundary();
      return;
    }

    const applyTopBoundary = () => {
      const node = messageStackRef.current;
      if (!node) {
        return;
      }
      // Match bottom-boundary ordering: stale detached restoration must be gone
      // before the user-owned seek write reaches synchronous consumers.
      cancelDetachedMessageStackRestore(scrollStateKey);
      cancelSettledScrollToBottom();
      cancelPaneProgrammaticBottomFollow();
      node.scrollTo({
        top: 0,
        behavior: "auto",
      });
      notifyMessageStackScrollWrite(node, {
        scrollKind: "seek",
        scrollSource: "user",
      });
      setTailFollowIntent(false);
      paneScrollPositions[scrollStateKey] = recordPaneScrollGeometry(node, {
        top: 0,
        shouldStick: false,
      });
    };
    const needsTrueStartPage =
      canRequestTranscriptBoundaryHistory && canHydrateOlderHistory;
    if (
      needsTrueStartPage &&
      activeSession &&
      pendingStartHistoryDemandRef.current?.key === scrollStateKey
    ) {
      return;
    }
    const navigationGeneration = beginMessageStackManualNavigation();
    // Home owns the viewport as soon as the command is accepted, not only after
    // a bounded history request completes. Re-apply the cancellation inside
    // applyTopBoundary because asynchronous loading can arm new restore work.
    cancelDetachedMessageStackRestore(scrollStateKey);
    cancelSettledScrollToBottom();
    cancelPaneProgrammaticBottomFollow();
    setTailFollowIntent(false);
    if (!needsTrueStartPage || !activeSession) {
      applyTopBoundary();
      return;
    }
    const requestedScrollStateKey = scrollStateKey;
    const demand = { key: requestedScrollStateKey };
    pendingStartHistoryDemandRef.current = demand;
    void requestSessionHistoryStartPage(activeSession.id).then(() => {
      if (pendingStartHistoryDemandRef.current === demand) {
        pendingStartHistoryDemandRef.current = null;
      }
      // A failed/superseded page request still honors the user's navigation
      // against the resident window. Silently swallowing the keypress makes a
      // transient history race indistinguishable from broken input.
      scheduleBoundary(navigationGeneration, applyTopBoundary);
    });
  }

  const handleMessageStackWheel = useStableEvent(
    function handleMessageStackWheel(event: WheelEvent) {
      if (
        isMessageStackWheelEventSuppressed(event) ||
        event.defaultPrevented ||
        event.ctrlKey
      ) {
        return;
      }

      const node = messageStackRef.current;
      if (!node) {
        return;
      }

      const { deltaY, nestedScrollableConsumes } =
        resolveMessageStackWheelRouting(event, node);
      if (Math.abs(deltaY) < 0.5) {
        return;
      }

      if (nestedScrollableConsumes) {
        return;
      }

      // A wheel gesture at the physical boundary (or in a transcript shorter
      // than its viewport) did not navigate away from the live tail. Detaching
      // here would turn harmless trackpad overscroll into a silent follow-off.
      if (
        !canMoveMessageStackByDelta(
          node.scrollTop,
          node.scrollHeight,
          node.clientHeight,
          deltaY,
        )
      ) {
        followVisibleTailFromDownwardInput(deltaY);
        return;
      }

      event.preventDefault();
      scrollMessageStackByDelta(deltaY, {
        scrollKind: "incremental",
        userInitiated: true,
      });
    },
  );

  const arbitrateMessageStackWheelBurst = useStableEvent(
    function arbitrateMessageStackWheelBurst(event: WheelEvent) {
      if (event.defaultPrevented || event.ctrlKey) {
        return;
      }
      const node = messageStackRef.current;
      if (!node) {
        return;
      }
      const { deltaY, nestedScrollableConsumes } =
        resolveMessageStackWheelRouting(event, node);
      if (
        Math.abs(deltaY) < 0.5 ||
        nestedScrollableConsumes
      ) {
        return;
      }

      // Blink can deliver several inertial wheel ticks after an app-owned
      // ArrowUp has already escaped the live bottom. Record even a no-op wheel
      // at the boundary so the newer key can supersede that entire gesture,
      // then keep extending its quiet window while residual ticks arrive.
      const burst = recordMessageStackWheelBurst(
        node,
        deltaY < 0 ? "up" : "down",
        resolveMessageStackInputTimestamp(event),
      );
      if (deltaY < 0) {
        // A same-direction wheel gesture is newer reader intent, not the stale
        // opposite motion this guard arbitrates.
        pendingKeyboardUpWheelGuardRef.current = null;
        supersededDownWheelBurstGenerationRef.current = null;
        supersededWheelBottomTickRef.current = null;
        lastSuppressedDownWheelDeltaRef.current = null;
        pendingDownWheelAccelerationRef.current = null;
        claimMessageStackNativeScrollOwnership(
          node,
          { direction: "up", owner: "wheel" },
          MESSAGE_STACK_WHEEL_OWNERSHIP_MS,
        );
        return;
      }
      const pendingKeyboardGuard = pendingKeyboardUpWheelGuardRef.current;
      const elapsedSinceKeyboardUp = pendingKeyboardGuard
        ? burst.lastEventAt - pendingKeyboardGuard.startedAt
        : Number.POSITIVE_INFINITY;
      const canAdoptUnprovenResidualBurst = Boolean(
        pendingKeyboardGuard?.node === node &&
          pendingKeyboardGuard.key === scrollStateKey &&
          !pendingKeyboardGuard.hasPreKeyboardWheelPrelude &&
          !pendingKeyboardGuard.adoptedPostKeyboardWheelBurst &&
          (elapsedSinceKeyboardUp < 0 || !event.cancelable) &&
          elapsedSinceKeyboardUp >= -SESSION_WHEEL_BURST_QUIET_MS &&
          elapsedSinceKeyboardUp <= SESSION_WHEEL_BURST_QUIET_MS,
      );
      if (canAdoptUnprovenResidualBurst && pendingKeyboardGuard) {
        // A bottom-pinned pane may have no preceding wheel tick to classify.
        // A queued tick timestamped before the key is already proven stale.
        // For a post-key tick without a prelude, only a non-cancelable Chromium
        // continuation is concrete enough to adopt.
        pendingKeyboardGuard.adoptedPostKeyboardWheelBurst = true;
        supersededDownWheelBurstGenerationRef.current = burst.generation;
      } else if (
        elapsedSinceKeyboardUp > SESSION_WHEEL_BURST_QUIET_MS &&
        supersededDownWheelBurstGenerationRef.current !== burst.generation
      ) {
        pendingKeyboardUpWheelGuardRef.current = null;
      }
      if (
        supersededDownWheelBurstGenerationRef.current === burst.generation &&
        pendingKeyboardGuard !== null
      ) {
        const deltaMagnitude = Math.abs(deltaY);
        const previousSuppressedDelta = lastSuppressedDownWheelDeltaRef.current;
        const pendingAcceleration = pendingDownWheelAccelerationRef.current;
        const isAccelerating =
          previousSuppressedDelta !== null &&
          deltaMagnitude > previousSuppressedDelta + 0.5;
        if (
          isAccelerating &&
          pendingAcceleration?.generation === burst.generation &&
          deltaMagnitude > pendingAcceleration.magnitude + 0.5
        ) {
          // A busy main thread can coalesce several mouse-wheel notches into
          // one larger delta. Require a second increasing tick before treating
          // magnitude as deliberate trackpad acceleration.
          supersededDownWheelBurstGenerationRef.current = null;
          pendingKeyboardUpWheelGuardRef.current = null;
          supersededWheelBottomTickRef.current = null;
          lastSuppressedDownWheelDeltaRef.current = null;
          pendingDownWheelAccelerationRef.current = null;
          claimMessageStackNativeScrollOwnership(
            node,
            { direction: "down", owner: "wheel" },
            MESSAGE_STACK_WHEEL_OWNERSHIP_MS,
          );
          return;
        }
        pendingDownWheelAccelerationRef.current = isAccelerating
          ? { generation: burst.generation, magnitude: deltaMagnitude }
          : null;
        lastSuppressedDownWheelDeltaRef.current = deltaMagnitude;
        supersededWheelBottomTickRef.current = {
          expiresAt: burst.lastEventAt + SESSION_WHEEL_BURST_QUIET_MS,
          generation: burst.generation,
          key: scrollStateKey,
          node,
          targetTop: Math.max(node.scrollHeight - node.clientHeight, 0),
        };
        markMessageStackWheelEventSuppressed(event);
        event.preventDefault();
      } else {
        pendingKeyboardUpWheelGuardRef.current = null;
        supersededDownWheelBurstGenerationRef.current = null;
        supersededWheelBottomTickRef.current = null;
        lastSuppressedDownWheelDeltaRef.current = null;
        pendingDownWheelAccelerationRef.current = null;
        claimMessageStackNativeScrollOwnership(
          node,
          { direction: "down", owner: "wheel" },
          MESSAGE_STACK_WHEEL_OWNERSHIP_MS,
        );
      }
    },
  );

  useEffect(() => {
    const node = messageStackRef.current;
    if (!node) {
      return;
    }
    const captureListener = (event: WheelEvent) =>
      arbitrateMessageStackWheelBurst(event);
    const listener = (event: WheelEvent) => handleMessageStackWheel(event);
    node.addEventListener("wheel", captureListener, {
      capture: true,
      passive: false,
    });
    node.addEventListener("wheel", listener, { passive: false });
    return () => {
      node.removeEventListener("wheel", captureListener, true);
      node.removeEventListener("wheel", listener);
    };
  }, [arbitrateMessageStackWheelBurst, handleMessageStackWheel]);

  const handleNestedTargetPageKey = useStableEvent(
    function handleNestedTargetPageKey(event: KeyboardEvent) {
      if (
        event.defaultPrevented ||
        (event.key !== "PageUp" && event.key !== "PageDown") ||
        !isNestedEditablePageKeyTarget(event.target)
      ) {
        return;
      }
      if (
        !(event.target instanceof Node) ||
        !paneRootRef.current?.contains(event.target)
      ) {
        return;
      }
      const node = messageStackRef.current;
      if (
        node?.contains(event.target) &&
        isMessageStackSelectionExtensionKey(event)
      ) {
        // Window capture runs before the transcript's React handler. Preserve
        // selection extension here as well so an editable target cannot turn a
        // shifted Page key into a pane boundary jump before React sees it.
        return;
      }

      const command = resolvePaneScrollCommand(
        {
          altKey: event.altKey,
          ctrlKey: event.ctrlKey,
          key: event.key,
          metaKey: event.metaKey,
          shiftKey: event.shiftKey,
        },
        event.target,
      );
      if (!command) {
        return;
      }

      event.preventDefault();
      if (command.kind === "boundary") {
        scrollMessageStackToBoundary(
          command.direction === "up" ? "top" : "bottom",
          resolveMessageStackInputTimestamp(event),
        );
        return;
      }

      if (node) {
        const publication = publishMessageStackKeyboardIntent(
          node,
          {
            direction: command.direction,
            scrollKind: "page_jump",
          },
          event,
        );
        takeMessageStackKeyboardPublicationAuthority(
          node,
          publication,
          true,
        );
      }
      scrollSessionMessageStackByPageJump(
        command.direction === "up" ? -1 : 1,
        resolveMessageStackInputTimestamp(event),
      );
    },
  );

  const handleDocumentMessageStackKeyboardIntent = useStableEvent(
    function handleDocumentMessageStackKeyboardIntent(event: KeyboardEvent) {
      if (
        !isActive ||
        !isSessionTabActive ||
        paneViewMode !== "session" ||
        event.defaultPrevented ||
        !isBodyTargetedMessageStackKeyboardEvent(event)
      ) {
        return;
      }
      const node = messageStackRef.current;
      if (!node) {
        return;
      }
      if (isMessageStackSelectionExtensionKey(event)) {
        // When the browser keeps transcript selection focus on document.body,
        // shifted navigation still belongs to selection extension. The pane's
        // body-key fallback must not turn it into a bounded jump or publish
        // scroll authority for motion that the browser never performs.
        return;
      }
      const paneCommand = resolvePaneScrollCommand(
        {
          altKey: event.altKey,
          ctrlKey: event.ctrlKey,
          key: event.key,
          metaKey: event.metaKey,
          shiftKey: event.shiftKey,
        },
        event.target,
      );
      if (paneCommand?.kind === "boundary") {
        if (!ownsBodyKeyboardScroll(paneCommand.direction)) {
          return;
        }
        event.preventDefault();
        scrollMessageStackToBoundary(
          paneCommand.direction === "up" ? "top" : "bottom",
          resolveMessageStackInputTimestamp(event),
        );
        return;
      }
      const keyboardIntent = resolveMessageStackKeyboardScrollIntent(
        event,
        node,
      );
      if (!keyboardIntent) {
        return;
      }
      if (!ownsBodyKeyboardScroll(keyboardIntent.direction)) {
        return;
      }
      const publication = publishMessageStackKeyboardIntent(
        node,
        keyboardIntent,
        event,
      );
      if (paneCommand?.kind === "page") {
        event.preventDefault();
        takeMessageStackKeyboardPublicationAuthority(
          node,
          publication,
          true,
        );
        scrollSessionMessageStackByPageJump(
          paneCommand.direction === "up" ? -1 : 1,
          publication.inputTimestamp,
        );
        return;
      }

      if (
        keyboardIntent.scrollKind === "incremental" &&
        (event.key === "ArrowUp" || event.key === "ArrowDown")
      ) {
        event.preventDefault();
        takeMessageStackKeyboardPublicationAuthority(node, publication, true);
        scrollMessageStackByDelta(
          keyboardIntent.direction === "up"
            ? -SESSION_ARROW_SCROLL_STEP_PX
            : SESSION_ARROW_SCROLL_STEP_PX,
          {
            keyboardDirection: keyboardIntent.direction,
            keyboardInputTimestamp: publication.inputTimestamp,
            scrollKind: "incremental",
            userInitiated: true,
          },
        );
        return;
      }

      // Space remains browser-owned after a click on non-focusable transcript
      // content, even when document.body is the key event target. Claim
      // detached authority before its first native scroll frame.
      takeMessageStackKeyboardPublicationAuthority(node, publication);
    },
  );

  function publishMessageStackKeyboardIntent(
    node: HTMLElement,
    keyboardIntent: MessageStackKeyboardScrollIntent,
    sourceKeyboardEvent: KeyboardEvent,
  ) {
    if (keyboardIntent.scrollKind === "seek") {
      // Boundary navigation is owned by scrollMessageStackToBoundary and must
      // never degrade into the ordinary user-intent pagination seam.
      return {
        detachFromBottomAtBoundary: false,
        direction: keyboardIntent.direction,
        inputTimestamp: resolveMessageStackInputTimestamp(sourceKeyboardEvent),
        shouldTakeAuthority: false,
      };
    }
    beginMessageStackManualNavigation();
    const viewportCanMove = canMoveMessageStackByDelta(
      node.scrollTop,
      node.scrollHeight,
      node.clientHeight,
      keyboardIntent.direction === "up" ? -1 : 1,
    );
    const detachFromBottomAtBoundary =
      !viewportCanMove &&
      keyboardIntent.direction === "up" &&
      canHydrateOlderHistory;

    // Publish both directions even at a resident-window boundary. History
    // demand consumes the intent even when the current DOM cannot move. If an
    // upward boundary will hydrate, the virtualizer also drops bottom
    // authority so page measurement cannot hide the newly prepended history.
    notifyMessageStackUserScrollIntent(node, {
      detachFromBottomAtBoundary,
      direction: keyboardIntent.direction,
      scrollKind: keyboardIntent.scrollKind,
      sourceKeyboardEvent,
      viewportCanMove,
    });
    return {
      detachFromBottomAtBoundary,
      direction: keyboardIntent.direction,
      inputTimestamp: resolveMessageStackInputTimestamp(sourceKeyboardEvent),
      shouldTakeAuthority: viewportCanMove || detachFromBottomAtBoundary,
    };
  }

  function takeMessageStackUserScrollAuthority(
    node: HTMLElement | null,
    direction: "down" | "up" | null = null,
  ) {
    if (node) {
      cancelConversationMessageEntryReveals(node);
    }
    clearLateBottomTickRejections();
    cancelDetachedMessageStackRestore(scrollStateKey);
    cancelPaneProgrammaticBottomFollow({
      rejectLateFrame: direction === "up",
    });
    if (!hasDetachedTailFollowAuthority() || getTailFollowIntent()) {
      markTailFollowDetachedByUser();
    }
  }

  function beginOverviewNavigation() {
    beginMessageStackManualNavigation();
    clearPendingKeyboardWheelGuard();
    takeMessageStackUserScrollAuthority(messageStackRef.current, "up");
  }

  function beginSearchNavigation() {
    // Only Find input owns navigation. The derived active match can also
    // change when a minimap seek publishes a different history window.
    const generation = beginMessageStackManualNavigation();
    const pending = pendingPromptSearchMountRef.current;
    if (pending?.scopeKey === scrollStateKey) {
      pending.navigationGeneration = generation;
    }
    virtualizerHandleRef.current?.beginUserScrollNavigation();
  }

  function takeMessageStackKeyboardPublicationAuthority(
    node: HTMLElement,
    publication: {
      detachFromBottomAtBoundary: boolean;
      direction: "down" | "up";
      inputTimestamp: number;
      shouldTakeAuthority: boolean;
    },
    hasImmediateScrollWrite = false,
  ) {
    const shouldTakeAuthority =
      hasImmediateScrollWrite
        ? publication.detachFromBottomAtBoundary
        : publication.shouldTakeAuthority;
    if (shouldTakeAuthority) {
      if (!hasImmediateScrollWrite && publication.shouldTakeAuthority) {
        updateWheelBurstAuthorityForKeyboard(
          node,
          publication.direction,
          publication.inputTimestamp,
        );
        claimMessageStackNativeScrollOwnership(
          node,
          { direction: publication.direction, owner: "keyboard" },
          MESSAGE_STACK_KEYBOARD_OWNERSHIP_MS,
        );
      }
      // Immediate Arrow/Page commands normally transfer authority through the
      // deterministic delta write. The one exception is an immovable upward
      // boundary whose older history will hydrate; there is no write in that
      // case, so detach before the prepend arrives.
      takeMessageStackUserScrollAuthority(node, publication.direction);
    }
  }

  useEffect(() => {
    if (!isActive || paneViewMode !== "session") {
      return;
    }

    const listener = (event: KeyboardEvent) => handleNestedTargetPageKey(event);
    window.addEventListener("keydown", listener, true);
    return () => {
      window.removeEventListener("keydown", listener, true);
    };
  }, [handleNestedTargetPageKey, isActive, paneViewMode]);

  useEffect(() => {
    if (!isActive || !isSessionTabActive || paneViewMode !== "session") {
      return;
    }
    // Bubble phase observes preventDefault from application key handlers while
    // still running before the browser performs its native transcript scroll.
    document.addEventListener(
      "keydown",
      handleDocumentMessageStackKeyboardIntent,
    );
    return () => {
      document.removeEventListener(
        "keydown",
        handleDocumentMessageStackKeyboardIntent,
      );
    };
  }, [
    handleDocumentMessageStackKeyboardIntent,
    isActive,
    isSessionTabActive,
    paneViewMode,
  ]);

  function scheduleSettledScrollToBottom(
    behavior: ScrollBehavior,
    options: {
      maxAttempts?: number;
      minAttempts?: number;
      onComplete?: () => void;
      preferVirtualizedBoundary?: boolean;
      scrollKind?: MessageStackScrollWriteKind;
    } = {},
  ) {
    cancelSettledScrollToBottom();

    const scheduledScrollStateKey = scrollStateKey;
    let frameId = 0;
    let cancelled = false;
    let completed = false;
    const maxAttempts = options.maxAttempts ?? 12;
    const minimumAttempts = resolveSettledScrollMinimumAttempts(
      maxAttempts,
      options.minAttempts,
    );
    const maximumDurationMs =
      maxAttempts * SESSION_BOTTOM_FOLLOW_REFERENCE_FRAME_MS;
    const minimumDurationMs =
      minimumAttempts * SESSION_BOTTOM_FOLLOW_REFERENCE_FRAME_MS;
    let previousScrollHeight = -1;
    let elapsedMs = 0;
    let stableDurationMs = 0;
    let previousFrameTimestamp: number | null = null;

    function complete() {
      if (cancelled || completed) {
        return;
      }

      completed = true;
      if (settledScrollToBottomCancelRef.current === cancel) {
        settledScrollToBottomCancelRef.current = null;
        settledScrollToBottomKindRef.current = null;
      }
      options.onComplete?.();
    }

    const tick = (frameTimestamp: number) => {
      frameId = 0;
      // cancelAnimationFrame cannot retract a callback the browser has already
      // dequeued. Re-check ownership inside the callback so a user detach or
      // scroll-scope change cannot be followed by one stale bottom write.
      if (cancelled || completed) {
        return;
      }
      if (currentScrollStateKeyRef.current !== scheduledScrollStateKey) {
        // The pane reuses one scroll container across session tabs. A frame
        // queued by the outgoing tab must never write into the incoming tab.
        cancel();
        return;
      }
      if (
        (options.preferVirtualizedBoundary || options.scrollKind === "bottom_follow") &&
        (hasDetachedTailFollowAuthority() || !reconcileTailFollowBeforeRepin())
      ) {
        cancelPaneProgrammaticBottomFollow();
        complete();
        return;
      }
      const measuredFrameDurationMs =
        previousFrameTimestamp === null
          ? SESSION_BOTTOM_FOLLOW_REFERENCE_FRAME_MS
          : frameTimestamp - previousFrameTimestamp;
      const frameDurationMs =
        Number.isFinite(measuredFrameDurationMs) && measuredFrameDurationMs > 0
          ? Math.min(
              measuredFrameDurationMs,
              SESSION_BOTTOM_FOLLOW_MAX_FRAME_MS,
            )
          : SESSION_BOTTOM_FOLLOW_REFERENCE_FRAME_MS;
      previousFrameTimestamp = frameTimestamp;
      elapsedMs += frameDurationMs;
      const node = messageStackRef.current;
      if (!node) {
        if (elapsedMs < maximumDurationMs) {
          frameId = window.requestAnimationFrame(tick);
        } else {
          complete();
        }
        return;
      }

      if (
        options.preferVirtualizedBoundary &&
        scrollVirtualizedMessageStackToBottom(node)
      ) {
        complete();
        return;
      }

      scrollToLatestMessage(
        behavior,
        elapsedMs <= minimumDurationMs,
        options.scrollKind,
        { frameDurationMs },
      );

      const bottomGap = Math.max(
        node.scrollHeight - node.clientHeight - node.scrollTop,
        0,
      );
      const settledBottomGap =
        options.scrollKind === "bottom_follow"
          ? SESSION_BOTTOM_FOLLOW_SNAP_DISTANCE_PX
          : SESSION_PHYSICAL_BOTTOM_TOLERANCE_PX;
      const heightStable =
        previousScrollHeight >= 0 &&
        Math.abs(node.scrollHeight - previousScrollHeight) <= 16;
      if (bottomGap <= settledBottomGap && heightStable) {
        stableDurationMs += frameDurationMs;
      } else {
        stableDurationMs = 0;
      }

      previousScrollHeight = node.scrollHeight;
      if (
        elapsedMs < maximumDurationMs &&
        (elapsedMs < minimumDurationMs ||
          stableDurationMs < SESSION_BOTTOM_FOLLOW_STABLE_MS)
      ) {
        frameId = window.requestAnimationFrame(tick);
      } else {
        if (
          options.scrollKind === "bottom_follow" &&
          bottomGap > settledBottomGap &&
          getTailFollowIntent() &&
          !hasDetachedTailFollowAuthority()
        ) {
          // The velocity budget is intentionally finite, but attachment is a
          // stronger contract: once that budget expires, finish at the current
          // physical bottom so the latest response cannot remain hidden with
          // no indicator or future wake-up.
          scrollToLatestMessage("auto", true, "bottom_follow", {
            snapBottomFollowBeforePaint: true,
          });
        }
        complete();
      }
    };

    const cancel = () => {
      cancelled = true;
      if (frameId !== 0) {
        window.cancelAnimationFrame(frameId);
      }
      if (settledScrollToBottomCancelRef.current === cancel) {
        settledScrollToBottomCancelRef.current = null;
        settledScrollToBottomKindRef.current = null;
      }
    };

    settledScrollToBottomCancelRef.current = cancel;
    settledScrollToBottomKindRef.current = options.scrollKind ?? null;
    frameId = window.requestAnimationFrame(tick);
    return cancel;
  }

  function cancelSettledScrollToBottom() {
    const cancel = settledScrollToBottomCancelRef.current;
    settledScrollToBottomCancelRef.current = null;
    settledScrollToBottomKindRef.current = null;
    cancel?.();
  }

  function handleMessageStackTouchStart(event: ReactTouchEvent<HTMLElement>) {
    const node = messageStackRef.current;
    paneTouchRef.current = node ? startMessageStackTouch(event.nativeEvent, node) : null;
    if (node) {
      clearPendingKeyboardWheelGuard();
      claimMessageStackNativeScrollOwnership(
        node,
        { direction: null, owner: "touch" },
        MESSAGE_STACK_BOTTOM_FOLLOW_SCROLL_MS,
      );
    }
  }

  function claimManualMessageStackScrollInput(
    event:
      | ReactWheelEvent<HTMLElement>
      | ReactTouchEvent<HTMLElement>
      | ReactKeyboardEvent<HTMLElement>
      | ReactMouseEvent<HTMLElement>,
  ) {
    const node = messageStackRef.current;
    if (event.type === "wheel" && "deltaY" in event) {
      if (!node) {
        return false;
      }
      const { deltaY } = resolveMessageStackWheelRouting(
        event.nativeEvent,
        node,
      );
      const canMove =
        !isMessageStackWheelEventSuppressed(event.nativeEvent) &&
        !event.defaultPrevented &&
        canMoveMessageStackByDelta(
          node.scrollTop,
          node.scrollHeight,
          node.clientHeight,
          deltaY,
        );
      if (canMove && Math.abs(deltaY) >= 0.5) {
        clearPendingKeyboardWheelGuard();
        claimMessageStackNativeScrollOwnership(
          node,
          {
            direction: deltaY < 0 ? "up" : "down",
            owner: "wheel",
          },
          MESSAGE_STACK_WHEEL_OWNERSHIP_MS,
        );
      }
      return canMove;
    }

    if (event.type === "touchmove" && "touches" in event) {
      if (!node) {
        return false;
      }
      const touch = measureMessageStackTouch(paneTouchRef.current, event.touches[0]);
      if (!touch) return false;
      const { deltaY, requiresStackMovement } = touch;
      const canMove = canMoveMessageStackByDelta(
        node.scrollTop,
        node.scrollHeight,
        node.clientHeight,
        deltaY,
      );
      if (requiresStackMovement || (canMove && Math.abs(deltaY) >= 0.5)) {
        clearPendingKeyboardWheelGuard();
        claimMessageStackNativeScrollOwnership(
          node,
          { direction: requiresStackMovement ? null : deltaY < 0 ? "up" : "down", owner: "touch" },
          MESSAGE_STACK_BOTTOM_FOLLOW_SCROLL_MS,
        );
      }
      // Only actual stack travel can detach a pan that started inside
      // a different scroll container or moved horizontally.
      if (requiresStackMovement) return false;
      const saved = paneScrollPositions[scrollStateKey];
      if ((saved?.anchor || saved?.queuedAnchor) && !getTailFollowIntent() &&
          ((saved.anchor && clampedReaderRef.current === saved.anchor) || atReaderScrollLimit(node)) &&
          readerMovementOrigin(node, saved.top) === undefined) {
        return false;
      }
      return canMove;
    }

    if (event.type === "keydown" && "key" in event) {
      const ownsKeyboardScroll = Boolean(
        node && resolveMessageStackKeyboardScrollIntent(event, node) !== null,
      );
      if (ownsKeyboardScroll && node) {
        clearMessageStackNativeScrollOwnership(node);
      }
      return ownsKeyboardScroll;
    }

    if (event.type === "mousedown") {
      if ("button" in event && event.button !== 0) {
        return false;
      }
      clearPendingKeyboardWheelGuard();
      claimMessageStackPointerScrollOwnership(event.currentTarget);
      if (event.target !== event.currentTarget) return false;
      if (getTailFollowIntent()) {
        // A press on padding or the thumb only starts a possible drag.
        // A track jump may already have moved the stack since capture.
        capturePointerEscape(event.currentTarget);
        return false;
      }
      const saved = paneScrollPositions[scrollStateKey];
      if (saved && readerMovementOrigin(event.currentTarget, saved.top) === undefined) {
        // Keep a pending Home or End through a padding click or thumb
        // press. A track jump may already have moved the stack by now.
        return false;
      }
      return true;
    }
    return false;
  }

  function handleMessageStackUserScrollIntent(
    event:
      | ReactWheelEvent<HTMLElement>
      | ReactTouchEvent<HTMLElement>
      | ReactKeyboardEvent<HTMLElement>
      | ReactMouseEvent<HTMLElement>,
  ) {
    // Nested scrollables (code/table panes), transcript controls, and gestures
    // that cannot change scrollTop do not transfer authority away from live
    // follow. Only a real transcript-navigation intent detaches the reader
    // from the viewport bottom.
    const node = messageStackRef.current;
    if (
      event.type === "wheel" &&
      isMessageStackWheelEventSuppressed(event.nativeEvent)
    ) {
      return;
    }
    if (
      event.type === "wheel" &&
      "deltaY" in event &&
      node &&
      resolveMessageStackWheelRouting(event.nativeEvent, node)
        .nestedScrollableConsumes
    ) {
      return;
    }
    if (!claimManualMessageStackScrollInput(event)) {
      return;
    }
    if (node) {
      if (event.type === "keydown" && "key" in event) {
        const keyboardIntent = resolveMessageStackKeyboardScrollIntent(
          event,
          node,
        );
        if (keyboardIntent) {
          if (
            canNestedScrollableConsumeWheel(
              event.target,
              node,
              keyboardIntent.direction === "up" ? -1 : 1,
            )
          ) {
            return;
          }
          const paneCommand = resolvePaneScrollCommand(
            {
              altKey: event.altKey,
              ctrlKey: event.ctrlKey,
              key: event.key,
              metaKey: event.metaKey,
              shiftKey: event.shiftKey,
            },
            node,
          );
          if (paneCommand?.kind === "boundary") {
            // The pane root handles this same bubbling key and owns the one
            // bounded start/tail history request.
            return;
          }
          const publication = publishMessageStackKeyboardIntent(
            node,
            keyboardIntent,
            event.nativeEvent,
          );
          if (paneCommand?.kind === "page") {
            takeMessageStackKeyboardPublicationAuthority(
              node,
              publication,
              true,
            );
            return;
          }
          if (
            keyboardIntent.scrollKind === "incremental" &&
            (event.key === "ArrowUp" || event.key === "ArrowDown")
          ) {
            event.preventDefault();
            takeMessageStackKeyboardPublicationAuthority(
              node,
              publication,
              true,
            );
            scrollMessageStackByDelta(
              keyboardIntent.direction === "up"
                ? -SESSION_ARROW_SCROLL_STEP_PX
                : SESSION_ARROW_SCROLL_STEP_PX,
              {
                keyboardDirection: keyboardIntent.direction,
                keyboardInputTimestamp: publication.inputTimestamp,
                scrollKind: "incremental",
                userInitiated: true,
              },
            );
            return;
          }
          takeMessageStackKeyboardPublicationAuthority(node, publication);
          return;
        }
      }
    }
    beginMessageStackManualNavigation();
    const inputDirection =
      event.type === "wheel" && "deltaY" in event
        ? event.deltaY < 0
          ? "up"
          : "down"
        : node
          ? peekMessageStackNativeScrollOwnership(node)?.direction ?? null
          : null;
    takeMessageStackUserScrollAuthority(node, inputDirection);
  }

  function handleMessageStackFocusCapture(event: ReactFocusEvent<HTMLElement>) {
    clearMessageStackNativeScrollOwnership(event.currentTarget, "focus");
    if (event.target === event.currentTarget) {
      return;
    }
    const target = event.target;
    if (!(target instanceof HTMLElement)) {
      return;
    }
    const nodeRect = event.currentTarget.getBoundingClientRect();
    const targetRect = target.getBoundingClientRect();
    const focusMayMoveViewport =
      targetRect.top < nodeRect.top - 1 ||
      targetRect.bottom > nodeRect.bottom + 1;
    if (!focusMayMoveViewport) {
      return;
    }
    // Focus can scroll without wheel/key input, but preventScroll focus is
    // equally common in transcript controls. Arm evidence, not detachment.
    const direction = targetRect.bottom > nodeRect.bottom + 1 ? "down" : "up";
    const node = event.currentTarget;
    armMessageStackFocusScrollOwnership(
      node,
      target,
      (provenDirection) => {
        beginMessageStackManualNavigation();
        takeMessageStackUserScrollAuthority(node, provenDirection);
        paneScrollPositions[scrollStateKey] =
          captureRecordedDetachedPaneScrollPosition(node);
        notifyMessageStackUserScrollIntent(node, {
          direction: provenDirection,
          scrollKind: "page_jump",
          viewportCanMove: true,
        });
        if (
          provenDirection === "down" &&
          !hasUnloadedNewerHistory &&
          isMessageStackAtPhysicalBottom(
            node.scrollTop,
            node.scrollHeight,
            node.clientHeight,
          )
        ) {
          // The proven focus operation, not a later geometry-only event,
          // brought the reader back to the actual tail.
          paneScrollPositions[scrollStateKey] = recordPaneScrollGeometry(node, {
            top: node.scrollTop,
            shouldStick: true,
          });
          setTailFollowIntent(true);
          setNewResponseIndicator(scrollStateKey, false);
        }
      },
    );
    notifyMessageStackUserScrollIntent(event.currentTarget, {
      pendingNativeMovement: true,
      detachFromBottomAtBoundary: false,
      direction,
      scrollKind: "page_jump",
      viewportCanMove: true,
    });
  }

  function detachOnNativeScroll(node: HTMLElement, direction: "up" | "down") {
    beginMessageStackManualNavigation();
    notifyMessageStackUserScrollIntent(node, {
      detachFromBottomAtBoundary: false,
      // Upward intent already detaches. Downward input needs a proven landing.
      ...(direction === "down" && { landedAwayFromBottom: true }),
      direction,
      scrollKind: "incremental",
      viewportCanMove: true,
    });
    takeMessageStackUserScrollAuthority(node, direction);
  }

  // While content grows the reader can travel down from the previous pin
  // and still stop short of the new end. Compare actual landings, including
  // any correction since the press, before scroll or a repin consumes them.
  function readPointerTravel(node: HTMLElement, ownership = peekMessageStackNativeScrollOwnership(node)) {
    if (ownership?.owner !== "pointer" && ownership?.owner !== "touch") return;
    const saved = paneScrollPositions[scrollStateKey];
    if (!saved) return;
    const previous = peekMessageStackVirtualizerPositionCorrection(node) ??
      recordedPaneScrollGeometry.get(saved)?.scrollTop ?? saved.top;
    if (previous >= Number.MAX_SAFE_INTEGER / 2) return;
    const delta = node.scrollTop - previous;
    if (Math.abs(delta) <= SESSION_INPUT_MOVEMENT_EPSILON_PX) return;
    if (atReaderScrollLimit(node)) return "limit";
    const direction = delta < 0 ? "up" : "down";
    if (ownership.direction === null || ownership.direction === direction) return direction;
  }

  function capturePointerEscape(node: HTMLElement, ownership = peekMessageStackNativeScrollOwnership(node)) {
    const travel = readPointerTravel(node, ownership);
    if (travel === "up" || travel === "down") {
      detachOnNativeScroll(node, travel);
      recordPointerLanding(node, "moved");
      return true;
    }
    if (travel === "limit") {
      // Release may be the only observation of a clamp before regrowth.
      recordMessageStackPassiveClamp(node);
      keepPaneScrollPositionPinned(node);
    }
    return false;
  }

  // A commit or measurement can beat both scroll and release. Observe the
  // gesture before a follow write replaces its landing with the new bottom.
  function reconcileTailFollowBeforeRepin() {
    if (!getTailFollowIntent()) return false;
    const node = messageStackRef.current;
    if (node) capturePointerEscape(node);
    return getTailFollowIntent();
  }

  function handleMessageStackScroll(event: ReactUIEvent<HTMLElement>) {
    const node = event.currentTarget;
    const nativeScrollOwnership =
      readMessageStackNativeScrollOwnershipForEvent(node, event.nativeEvent);
    if (getTailFollowIntent() && capturePointerEscape(node, nativeScrollOwnership)) {
      clearSeenTailIndicator();
      return;
    }
    const movedFrom = readerMovementOrigin(node);
    if (
      movedFrom === undefined &&
      detachedScrollRestoreController.consumeNativeScroll({
        key: scrollStateKey,
        node,
        publishSavedTarget: (targetTop) => {
          setTailFollowIntent(false, { preserveDetachedRestore: true });
          paneScrollPositions[scrollStateKey] = recordPaneScrollGeometry(
            node,
            preserveDetachedPaneScrollAnchor(
              paneScrollPositions[scrollStateKey],
              targetTop,
            ),
          );
          if (hasUnloadedNewerHistory) {
            setNewResponseIndicator(scrollStateKey, true);
          }
        },
      })
    ) {
      clearMessageStackVirtualizerPositionCorrection(node);
      clearSeenTailIndicator();
      return;
    }
    const isVirtualizerPositionCorrection =
      consumeMessageStackVirtualizerPositionCorrection(node);
    const previousScrollPosition = paneScrollPositions[scrollStateKey];
    const previousGeometry = previousScrollPosition
      ? recordedPaneScrollGeometry.get(previousScrollPosition)
      : undefined;
    const pointerOrTouch =
      nativeScrollOwnership?.owner === "pointer" || nativeScrollOwnership?.owner === "touch";
    const previousTop = movedFrom ??
      (pointerOrTouch && previousScrollPosition?.shouldStick ? previousGeometry?.scrollTop : undefined) ??
      previousScrollPosition?.top;
    const recordedTop =
      typeof previousTop !== "number"
        ? undefined
        : previousTop >= Number.MAX_SAFE_INTEGER / 2
          ? previousGeometry
            ? Math.max(
                previousGeometry.scrollHeight - previousGeometry.clientHeight,
                0,
              )
            : undefined
          : previousTop;
    const hasDetachedTailFollow = hasDetachedTailFollowAuthority();
    const preservesFollowAuthority = nativeScrollPreservesFollowAuthority({
      tailFollowIntent: getTailFollowIntent(),
      isDetachedFromBottom: hasDetachedTailFollow,
      ownership: nativeScrollOwnership,
      scrollDelta:
        typeof recordedTop === "number" ? node.scrollTop - recordedTop : 0,
    });
    const contentDidNotShrink =
      previousGeometry !== undefined &&
      node.scrollHeight >= previousGeometry.scrollHeight;
    // A taller viewport (composer or pending card shrinking, a panel
    // collapsing) clamps scrollTop below the recorded bottom without any
    // reader input. The reader is still at the physical bottom, so that frame
    // is not an upward escape and must keep tail-follow attached.
    const isViewportGrowthClamp =
      previousGeometry !== undefined &&
      typeof recordedTop === "number" &&
      isViewportGrowthBottomClamp({
        previousScrollTop: recordedTop,
        previousScrollHeight: previousGeometry.scrollHeight,
        previousClientHeight: previousGeometry.clientHeight,
        currentScrollTop: node.scrollTop,
        currentScrollHeight: node.scrollHeight,
        currentClientHeight: node.clientHeight,
      });
    const isAtPhysicalBottom = isMessageStackAtPhysicalBottom(
      node.scrollTop,
      node.scrollHeight,
      node.clientHeight,
    );
    // A genuine upward reader movement can never end at the physical bottom
    // while content did not shrink. A drop that still lands there is a browser
    // clamp or sub-pixel viewport jitter (for example the footer changing
    // height by one pixel between two frames), which the recorded geometry
    // cannot always witness; such a frame must not detach tail-follow.
    const movedUpFromRecordedPosition =
      !preservesFollowAuthority &&
      typeof recordedTop === "number" &&
      !pointerOrTouch && contentDidNotShrink && !isViewportGrowthClamp && !isAtPhysicalBottom &&
      node.scrollTop < recordedTop - SESSION_INPUT_MOVEMENT_EPSILON_PX;
    const movedDownFromRecordedPosition =
      messageStackNativeScrollOwnershipMovesTowardBottom(
        nativeScrollOwnership,
      ) &&
      typeof recordedTop === "number" &&
      node.scrollTop > recordedTop + SESSION_INPUT_MOVEMENT_EPSILON_PX;
    const tailFollowIsDetached =
      hasDetachedTailFollow || !getTailFollowIntent();
    const movedUpAfterUserEscape =
      hasDetachedTailFollow &&
      typeof recordedTop === "number" &&
      node.scrollTop < recordedTop;
    const shouldStick =
      node.scrollHeight - node.scrollTop - node.clientHeight <
      SESSION_STICKY_BOTTOM_BAND_PX;
    const inputTimestamp = resolveMessageStackInputTimestamp(event.nativeEvent);
    const wallClockNow = performance.now();
    const supersededWheelBottomTick = supersededWheelBottomTickRef.current;
    const cancelledBottomFollowTick = cancelledBottomFollowTickRef.current;
    const matchesSupersededWheelBottomTick = Boolean(
      supersededWheelBottomTick &&
        supersededWheelBottomTick.key === scrollStateKey &&
        supersededWheelBottomTick.node === node &&
        supersededWheelBottomTick.expiresAt >= inputTimestamp &&
        Math.abs(node.scrollTop - supersededWheelBottomTick.targetTop) <=
          SESSION_PHYSICAL_BOTTOM_TOLERANCE_PX,
    );
    const matchesCancelledBottomFollowTick = Boolean(
      cancelledBottomFollowTick &&
        cancelledBottomFollowTick.key === scrollStateKey &&
        cancelledBottomFollowTick.node === node &&
        cancelledBottomFollowTick.expiresAt >= wallClockNow &&
        Math.abs(
          node.scrollTop - Math.max(node.scrollHeight - node.clientHeight, 0),
        ) <=
          SESSION_PHYSICAL_BOTTOM_TOLERANCE_PX,
    );
    if (
      supersededWheelBottomTick &&
      supersededWheelBottomTick.expiresAt < inputTimestamp
    ) {
      supersededWheelBottomTickRef.current = null;
    }
    if (
      cancelledBottomFollowTick &&
      cancelledBottomFollowTick.expiresAt < wallClockNow
    ) {
      cancelledBottomFollowTickRef.current = null;
    }
    // Keep the signed offset while layout temporarily puts it past the end.
    // A queued scroll with no movement can also arrive after regrowth but
    // before the measurement correction. Neither is a new reading position.
    const anchor = tailFollowIsDetached ? previousScrollPosition?.anchor : undefined;
    const movedDuringRestore = !isVirtualizerPositionCorrection && movedFrom !== undefined;
    const landing = tailFollowIsDetached && !movedDownFromRecordedPosition && !movedDuringRestore &&
      classifyPaneReaderLanding(node, previousScrollPosition, clampedReaderRef.current);
    if (landing === "removed") {
      adoptReachablePosition(node, { removed: anchor });
      clearSeenTailIndicator();
      return;
    }
    if (movedDuringRestore) {
      cancelDetachedMessageStackRestore();
    }
    const retainedPosition = landing === "clamped" || landing === "unchanged"
      ? recordPaneScrollGeometry(
          node,
          preserveDetachedPaneScrollAnchor(previousScrollPosition, node.scrollTop),
        )
      : undefined;
    if (landing === "clamped") {
      clampedReaderRef.current = anchor;
      recordMessageStackPassiveClamp(node);
    } else if (node.scrollTop !== recordedTop) {
      clampedReaderRef.current = undefined;
    }
    if (hasUnloadedNewerHistory) {
      cancelPaneProgrammaticBottomFollow();
      cancelSettledScrollToBottom();
      setTailFollowIntent(false);
      paneScrollPositions[scrollStateKey] =
        retainedPosition ?? captureRecordedDetachedPaneScrollPosition(node);
      setNewResponseIndicator(scrollStateKey, true);
      return;
    }
    const paneProgrammaticBottomFollowIsActive =
      isPaneProgrammaticBottomFollowActive();
    if (
      paneProgrammaticBottomFollowIsActive &&
      !movedUpFromRecordedPosition
    ) {
      const targetTop = Math.max(node.scrollHeight - node.clientHeight, 0);
      setTailFollowIntent(true);
      paneScrollPositions[scrollStateKey] = recordPaneScrollGeometry(node, {
        top: targetTop,
        shouldStick: true,
      });
      setNewResponseIndicator(scrollStateKey, false);
      if (targetTop - node.scrollTop <= SESSION_PHYSICAL_BOTTOM_TOLERANCE_PX) {
        cancelPaneProgrammaticBottomFollow();
      }
      return;
    }
    if (paneProgrammaticBottomFollowIsActive) {
      // An owned upward frame interrupts even an active bottom-follow write.
      cancelPaneProgrammaticBottomFollow({ rejectLateFrame: true });
    }
    if (retainedPosition) {
      paneScrollPositions[scrollStateKey] = retainedPosition;
      clearSeenTailIndicator();
      return;
    }
    if (hasDetachedTailFollow && isVirtualizerPositionCorrection) {
      // The virtualizer preserved the visible message anchor after a page-
      // height, prepend, or mounted-range correction. It owns this one native
      // scroll event, but it does not own tail-follow: persist the corrected
      // geometry while keeping the reader detached.
      paneScrollPositions[scrollStateKey] =
        captureRecordedDetachedPaneScrollPosition(node);
      setTailFollowIntent(false);
      cancelSettledScrollToBottom();
      clearSeenTailIndicator();
      return;
    }
    if (movedUpAfterUserEscape || movedUpFromRecordedPosition) {
      // Persist an existing escape, or transfer authority from a matching
      // native-input owner. Geometry alone cannot manufacture reader intent.
      if (
        movedUpFromRecordedPosition &&
        (!hasDetachedTailFollow || getTailFollowIntent())
      ) {
        // Every pane detach path must synchronously publish the normalized
        // intent so pane and virtualizer authority cannot disagree for even
        // one commit. The existing detached-authority guard prevents a second
        // publication when the keydown producer already ran.
        detachOnNativeScroll(node, "up");
      }
      paneScrollPositions[scrollStateKey] =
        captureRecordedDetachedPaneScrollPosition(node);
      setTailFollowIntent(false);
      cancelSettledScrollToBottom();
    } else if (
      hasDetachedTailFollow &&
      typeof recordedTop === "number" &&
      node.scrollTop > recordedTop + 1 &&
      nativeScrollOwnership === null &&
      (matchesSupersededWheelBottomTick ||
        matchesCancelledBottomFollowTick) &&
      isAtPhysicalBottom
    ) {
      // Only two explicit producers may rewind a detached bottom landing: a
      // wheel generation superseded by the newer key, or a bottom-follow that
      // the reader just cancelled. Natural touch/pointer/focus movement and
      // unowned movement after either bounded token expires may reattach.
      writeMessageStackScrollTopImmediately(node, recordedTop);
      notifyMessageStackScrollWrite(node, {
        scrollKind: "position_restore",
      });
      paneScrollPositions[scrollStateKey] =
        captureRecordedDetachedPaneScrollPosition(node, recordedTop);
      setTailFollowIntent(false);
      cancelSettledScrollToBottom();
    } else if (tailFollowIsDetached && !isAtPhysicalBottom) {
      // A manual gesture owns the viewport until it reaches the real bottom.
      // The wider sticky-bottom band is useful for absorbing layout jitter
      // while attached, but must never re-enable bottom-follow intent after a
      // small deliberate scroll away from the tail.
      paneScrollPositions[scrollStateKey] =
        captureRecordedDetachedPaneScrollPosition(node);
      setTailFollowIntent(false);
      cancelSettledScrollToBottom();
    } else if (
      (!tailFollowIsDetached && shouldStick) ||
      (tailFollowIsDetached &&
        movedDownFromRecordedPosition &&
        isOwnedReaderArrival(node, nativeScrollOwnership))
    ) {
      // Reaching the physical bottom through a real downward reader movement
      // is the natural reattachment action. A shrink can make an unchanged
      // detached position become the physical bottom; that geometry change
      // must not manufacture bottom-follow authority and replay a later pin.
      // Do not require a whole CSS pixel here: fractional zoom can leave only
      // a 0.5px input-owned step to the reachable bottom.
      resumeFollowingAtBottom(node);
    } else if (hasDetachedTailFollow || !getTailFollowIntent()) {
      paneScrollPositions[scrollStateKey] =
        captureRecordedDetachedPaneScrollPosition(node);
      setTailFollowIntent(false);
      cancelSettledScrollToBottom();
    } else {
      keepPaneScrollPositionPinned(node);
      setNewResponseIndicator(scrollStateKey, false);
    }
    clearSeenTailIndicator();
  }

  function scheduleDetachedMessageStackRestore(targetTop: number) {
    const restoreKey = scrollStateKey;
    return detachedScrollRestoreController.schedule({
      host: {
        getCurrentKey: () => currentScrollStateKeyRef.current,
        getNode: () => messageStackRef.current,
        isTailFollowAttached: getTailFollowIntent,
        adoptMovedReader,
        notifyPositionRestore: (node) => {
          notifyMessageStackScrollWrite(node, {
            scrollKind: "position_restore",
          });
          const pending = pendingReaderRestoreRef.current;
          if (pending?.key === restoreKey && !pending.accepted) {
            // This request's own numeric fallback is not newer user input.
            pending.fallbackTop = node.scrollTop;
            pending.navigationGeneration = pending.handle?.getUserScrollGeneration();
          }
        },
        publishReachablePosition: (top) => {
          setTailFollowIntent(false, { preserveDetachedRestore: true });
          const currentNode = messageStackRef.current;
          const position = preserveDetachedPaneScrollAnchor(
            paneScrollPositions[restoreKey],
            top,
          );
          paneScrollPositions[restoreKey] = currentNode
            ? recordPaneScrollGeometry(currentNode, position)
            : position;
        },
        publishSavedTarget: (top) => {
          setTailFollowIntent(false, { preserveDetachedRestore: true });
          const currentNode = messageStackRef.current;
          const position = preserveDetachedPaneScrollAnchor(
            paneScrollPositions[restoreKey],
            top,
          );
          paneScrollPositions[restoreKey] = currentNode
            ? recordPaneScrollGeometry(currentNode, position)
            : position;
        },
        publishUnloadedNewerHistory: () => {
          if (hasNewerHistoryRef.current) {
            setNewResponseIndicator(restoreKey, true);
          }
        },
      },
      key: restoreKey,
      targetTop,
    });
  }

  // A gesture boundary or page resize can observe a passive clamp before
  // scroll. Preserve the measured depth in both owners before regrowth.
  function adoptMeasuredLanding(node: HTMLElement, source: "press" | "release" | "resize") {
    const movement = virtualizerHandleRef.current?.getUnreportedScroll?.();
    if (!movement || (source === "resize" && node.scrollTop >= movement.top)) return false;
    if (source !== "press") supersedeNavigationOnDrag(node, true);
    settleMeasuredReader(node, false, movement);
    if (!getTailFollowIntent()) recordPointerLanding(node, "moved", movement.top);
    return true;
  }

  function recordPointerLanding(node: HTMLElement, reason: "stationary" | "moved", measuredTop?: number) {
    const saved = paneScrollPositions[scrollStateKey];
    const previousTop = measuredTop ?? saved?.top;
    const clamp = saved?.anchor && previousTop !== undefined && node.scrollTop < previousTop
      ? classifyMountedMessageAnchorClamp(node, node, saved.anchor, previousTop) : null;
    const queuedClamp = saved?.queuedAnchor && node.scrollTop < saved.top && atReaderScrollLimit(node);
    if (clamp?.kind === "clamped" || queuedClamp) {
      clampedReaderRef.current = clamp?.kind === "clamped" ? clamp.anchor : undefined;
      paneScrollPositions[scrollStateKey] = recordPaneScrollGeometry(
        node, preserveDetachedPaneScrollAnchor(saved, node.scrollTop),
      );
      recordMessageStackPassiveClamp(node);
    } else if (reason === "stationary") {
      return;
    } else {
      clearMessageStackVirtualizerPositionCorrection(node);
    }
    virtualizerHandleRef.current?.recordReaderPosition?.(node.scrollTop, saved?.anchor ?? null, {
      moved: reason === "moved",
      clampedSlotTop: clamp?.kind === "clamped" ? clamp.slotTop : undefined,
    });
  }

  function readerBaseline(settledTop?: number) {
    const pending = pendingReaderRestoreRef.current;
    // A temporary window can scroll before the native event or generation
    // change. Track its actual landing separately from the requested point.
    if (pending?.key !== scrollStateKey) {
      // A removed prompt or a numeric-only position has no pending row.
      // Compare input with the clamped landing, not the unreachable target.
      return detachedScrollRestoreController.getLandedTop(scrollStateKey) ?? settledTop;
    }
    return pending.accepted ? paneScrollPositions[scrollStateKey]?.top : pending.fallbackTop;
  }

  function readerMovementOrigin(node: HTMLElement, settledTop?: number) {
    const pending = pendingReaderRestoreRef.current;
    const previousTop = readerBaseline(settledTop);
    if (previousTop === undefined) return;
    const correction = peekMessageStackVirtualizerPositionCorrection(node);
    const origin = correction ?? previousTop;
    if (movedFromReaderPosition(node, origin)) return origin;
    if (pending?.key === scrollStateKey && !pending.accepted) {
      // A passive clamp must still be recognized after the range grows.
      pending.fallbackTop = node.scrollTop;
      if (correction !== undefined && correction !== node.scrollTop) {
        clearMessageStackVirtualizerPositionCorrection(node);
      }
    }
  }

  function adoptMovedReader(node: HTMLElement, settledTop?: number, options?: { captureOnly: boolean }) {
    const origin = readerMovementOrigin(node, settledTop);
    if (origin === undefined) return false;
    // Resize can adopt a drag before scroll or release. Invalidate the
    // pending jump before that adoption replaces the movement baseline.
    if (!options?.captureOnly) supersedeNavigationOnDrag(node, true);
    if (!followOwnedArrival(node, node.scrollTop - origin)) adoptReachablePosition(node, options);
    return true;
  }

  function settleMeasuredReader(
    node: HTMLElement, departing: boolean,
    movement: MeasuredReaderMovement | undefined = virtualizerHandleRef.current?.getUnreportedScroll?.(),
  ) {
    if (!movement) return false;
    if (!movement.ownedArrival || !followOwnedArrival(node, movement.deltaPx, departing ? "departure" : "measured")) {
      // Persist the actual landing and the original reading point together.
      // A clamp can hide part of the message before the next measurement.
      cancelDetachedMessageStackRestore();
      paneScrollPositions[scrollStateKey] = recordPaneScrollGeometry(node, {
        anchor: movement.anchor, top: node.scrollTop, shouldStick: false,
      });
    }
    return true;
  }

  function followOwnedArrival(node: HTMLElement, deltaPx: number, source: "current" | "measured" | "departure" = "current") {
    // A selection drag may reach the end during a provisional restore.
    // Resolve its ownership before recapture erases the downward movement.
    if (hasNewerHistoryRef.current || deltaPx <= SESSION_INPUT_MOVEMENT_EPSILON_PX) return false;
    if (source === "current" && !isOwnedReaderArrival(node)) return false;
    if (source === "measured") {
      // The end may have moved since measurement. Publish even a no-op
      // pin so the list releases any outstanding detached retry.
      clearMessageStackVirtualizerPositionCorrection(node);
      scrollToLatestMessage("auto", true, "bottom_follow", { snapBottomFollowBeforePaint: true });
    } else {
      // Departure only records intent. Never scroll the outgoing tab.
      resumeFollowingAtBottom(node);
    }
    return true;
  }

  function adoptReachablePosition(
    node: HTMLElement,
    { removed, captureOnly }: { removed?: PaneScrollPosition["anchor"]; captureOnly?: boolean } = {},
  ) {
    // Releasing the scoped request also invalidates the virtualizer's
    // deferred copy when a card collapse removed the requested point.
    const pending = pendingReaderRestoreRef.current;
    const returning = pending?.key === scrollStateKey;
    const held = clampedReaderRef.current;
    const landing = removed
      ? shortenedMessageLanding(node, removed, returning && pending.anchor !== held)
      : undefined;
    cancelDetachedMessageStackRestore();
    if (captureOnly) {
      // Neither a pointer release nor a tab departure writes the viewport.
      paneScrollPositions[scrollStateKey] = landing ?? captureRecordedDetachedPaneScrollPosition(node);
      return;
    }
    if (landing) writeMessageStackScrollTopImmediately(node, landing.top);
    const position = captureRecordedDetachedPaneScrollPosition(node);
    paneScrollPositions[scrollStateKey] = position;
    if (returning || virtualizerHandleRef.current) {
      // Keeping the current top produces no native scroll to update the list.
      notifyMessageStackScrollWrite(node, {
        scrollKind: "position_restore", adoptedAnchor: position.anchor,
      });
    }
  }

  function restoreMountedDetachedMessageAnchor(
    node: HTMLElement,
    saved: PaneScrollPosition,
    activating = false,
  ) {
    // A second resize can beat the same native scroll. Measure the new
    // point now so only subsequent layout shifts are compensated.
    if (!activating && adoptMovedReader(node, saved.top)) return true;
    const anchor = saved.anchor ?? saved.queuedAnchor;
    if (!anchor) return false;
    const slot = "messageId" in anchor
      ? findMountedMessageSlotById(node, anchor.messageId)
      : findQueuedSlot(node, anchor.itemKey);
    if (!slot) return false;
    if (saved.anchor && messageAnchorPointWasRemoved(slot, saved.anchor)) {
      adoptReachablePosition(node, { removed: saved.anchor });
      return true;
    }
    let landing = measureMountedAnchorRestore(node, slot, anchor);
    if (!activating && landing.restored && !clampedReaderRef.current && !pendingReaderRestoreRef.current) {
      return true;
    }
    const previousTop = node.scrollTop;
    if (Math.abs(previousTop - landing.targetTop) > ANCHOR_TOLERANCE_PX) {
      writeMessageStackScrollTopImmediately(node, landing.targetTop);
      landing = measureMountedAnchorRestore(node, slot, anchor);
    }
    // Transfer ownership on activation even at the same numeric top. An
    // unchanged retry must leave the thumb's final native scroll intact.
    if (activating || node.scrollTop !== previousTop) {
      notifyMessageStackScrollWrite(node, { scrollKind: "position_restore" });
    }
    setTailFollowIntent(false, { preserveDetachedRestore: true });
    paneScrollPositions[scrollStateKey] = recordPaneScrollGeometry(
      node, preserveDetachedPaneScrollAnchor(saved, node.scrollTop),
    );
    // The page observer owns later changes to a mounted queue item. It
    // must never enter the resident history lookup or its retry machinery.
    if (!saved.anchor) return true;
    const { restored } = landing;
    if (restored) {
      clampedReaderRef.current = undefined;
    } else if (!virtualizerHandleRef.current) {
      // A settled card can reload while later rows keep the stack scrollable.
      // Preserve the point through our provisional write and its scroll event.
      clampedReaderRef.current = saved.anchor;
      pendingReaderRestoreRef.current ??= {
        anchor: saved.anchor, key: scrollStateKey, handle: null, accepted: true,
      };
    }
    const pending = pendingReaderRestoreRef.current;
    if (pending?.key === scrollStateKey && pending.anchor === saved.anchor) {
      pending.accepted = true;
      if (restored) completeDetachedReaderRestore(pending);
    }
    return restored;
  }

  function completeDetachedReaderRestore(
    pending: NonNullable<typeof pendingReaderRestoreRef.current>,
  ) {
    if (pendingReaderRestoreRef.current !== pending) return;
    pendingReaderRestoreRef.current = null;
    clampedReaderRef.current = undefined;
    pending.unsubscribe?.();
    const node = messageStackRef.current;
    if (node) {
      paneScrollPositions[pending.key] = recordPaneScrollGeometry(node, {
        anchor: pending.anchor, shouldStick: false, top: node.scrollTop,
      });
    }
  }

  function retryDetachedReaderRestore(
    pending = pendingReaderRestoreRef.current,
  ): boolean {
    const isCurrent = () => pending !== null &&
      pendingReaderRestoreRef.current === pending &&
      currentScrollStateKeyRef.current === pending.key;
    const node = messageStackRef.current;
    if (!pending || !isCurrent() || !node) return false;

    if (!pending.accepted && adoptMovedReader(node)) return true;
    const handle = virtualizerHandleRef.current;
    if (handle !== pending.handle) {
      pending.unsubscribe?.();
      pending.handle = handle;
      pending.accepted = false;
      pending.navigationGeneration = handle?.getUserScrollGeneration();
      pending.unsubscribe = handle?.subscribeToCommittedLayout?.(() => {
        retryDetachedReaderRestore(pending);
      });
    }
    if (handle && pending.navigationGeneration !== undefined &&
        handle.getUserScrollGeneration() !== pending.navigationGeneration) {
      cancelDetachedMessageStackRestore(pending.key);
      return false;
    }
    if (handle) {
      // The committed-layout subscription runs before the list refines its
      // deferred copy. Revoke both copies if the reader already moved.
      if (adoptMovedReader(node)) return true;
      const slot = findMountedMessageSlotById(node, pending.anchor.messageId);
      if (slot && messageAnchorPointWasRemoved(slot, pending.anchor)) {
        adoptReachablePosition(node, { removed: pending.anchor });
        return true;
      }
      if (pending.accepted) return true;
      const accepted = handle.restoreViewportAnchor(pending.anchor, {
        isCurrent,
        beforeRestore: () => detachedScrollRestoreController.cancel(pending.key),
        onRestored: () => completeDetachedReaderRestore(pending),
      });
      pending.accepted = accepted;
      // The two tabs may share the same reachable scrollTop, in which case
      // no native scroll follows. Measure the next gesture from the actual
      // landing while keeping the original message offset for refinement.
      if (accepted && isCurrent()) {
        paneScrollPositions[pending.key] = recordPaneScrollGeometry(node, {
          anchor: pending.anchor, shouldStick: false, top: node.scrollTop,
        });
      }
      // position_restore advances the virtualizer generation synchronously.
      // Only later navigation may invalidate this accepted correction.
      pending.navigationGeneration = handle.getUserScrollGeneration();
      return accepted;
    }
    if (!findMountedMessageSlotById(node, pending.anchor.messageId)) return false;
    detachedScrollRestoreController.cancel(pending.key);
    restoreMountedDetachedMessageAnchor(node, {
      anchor: pending.anchor, shouldStick: false, top: node.scrollTop,
    });
    // A mounted but clamped slot remains unresolved, not a numeric success.
    return true;
  }

  function restorePinnedMessageStackBeforePaint(node: HTMLElement) {
    // A tab switch reuses the pane's scroll container. Waiting until the first
    // animation frame would paint the newly active transcript at the previous
    // tab's offset and then visibly jump it to the bottom. Establish attached
    // geometry during the layout phase; the settled follow below remains
    // responsible for measurements that arrive after this commit.
    resizeMeasurementBaselineRef.current = captureResizeMeasurement(node);
    writeMessageStackScrollTopImmediately(
      node,
      Math.max(node.scrollHeight - node.clientHeight, 0),
    );
    notifyMessageStackScrollWrite(node, {
      scrollKind: "bottom_pin",
    });
    setTailFollowIntent(true);
    paneScrollPositions[scrollStateKey] = recordPaneScrollGeometry(node, {
      top: Number.MAX_SAFE_INTEGER,
      shouldStick: true,
    });
    setNewResponseIndicator(scrollStateKey, false);
  }

  // Dispatch moves a pending prompt into the transcript under the same ID.
  // Transfer its depth before activation tries the old numeric scrollTop.
  // While active, the normal layout retry below handles the same handoff.
  useLayoutEffect(() => {
    if (!isSessionTabActive || paneViewMode !== "session" || getTailFollowIntent()) return;
    const node = messageStackRef.current;
    const saved = paneScrollPositions[scrollStateKey];
    const queued = saved?.queuedAnchor;
    const prefix = "pendingPrompt:";
    if (!node || !queued?.itemKey.startsWith(prefix) || findQueuedSlot(node, queued.itemKey)) return;
    const messageId = queued.itemKey.slice(prefix.length);
    if (!activeSession?.messages.some(message =>
      message.id === messageId && message.type === "text" && message.author === "you")) return;
    const anchor = { messageId, viewportOffsetPx: queued.viewportOffsetPx };
    cancelDetachedMessageStackRestore();
    paneScrollPositions[scrollStateKey] = { anchor, top: saved.top, shouldStick: false };
    pendingReaderRestoreRef.current = {
      anchor, key: scrollStateKey, handle: null, accepted: false, fallbackTop: node.scrollTop,
    };
  }, [activeSession?.messages, isSessionTabActive, paneViewMode, scrollStateKey]);

  useLayoutEffect(() => {
    let restoreCleanup: (() => void) | undefined;
    const restoreKey = scrollStateKey;
    if (!isSessionTabActive || paneViewMode !== "session") {
      return undefined;
    }
    const node = messageStackRef.current;
    if (!node) {
      return undefined;
    }

    if (paneScrollPositions[scrollStateKey]) {
      const saved = paneScrollPositions[scrollStateKey];
      if (saved.shouldStick || getTailFollowIntent()) {
        restorePinnedMessageStackBeforePaint(node);
        restoreCleanup = scheduleSettledScrollToBottom("auto", {
          maxAttempts: 60,
          preferVirtualizedBoundary: true,
        });
      } else {
        // A scroll controller from the previous tab must not survive into a
        // saved detached position. Virtualized geometry can also be
        // temporarily shorter than the saved target while its pages remount;
        // preserve that target and retry instead of converting it to a bottom
        // pin, which would permanently lose the user's reading position.
        cancelPaneProgrammaticBottomFollow();
        cancelSettledScrollToBottom();
        setTailFollowIntent(false, { preserveDetachedRestore: true });
        if (saved.anchor) {
          pendingReaderRestoreRef.current = {
            anchor: saved.anchor, key: restoreKey, handle: null, accepted: false,
          };
        }
        const restoredQueue = saved.queuedAnchor && restoreMountedDetachedMessageAnchor(node, saved, true);
        if (!restoredQueue && !retryDetachedReaderRestore()) {
          restoreCleanup = scheduleDetachedMessageStackRestore(saved.top);
        }
      }
    } else if (defaultScrollToBottom) {
      restorePinnedMessageStackBeforePaint(node);
      restoreCleanup = scheduleSettledScrollToBottom("auto", {
        maxAttempts: 60,
        preferVirtualizedBoundary: true,
      });
    } else {
      writeMessageStackScrollTopImmediately(node, 0);
      notifyMessageStackScrollWrite(node);
      setTailFollowIntent(false);
      paneScrollPositions[scrollStateKey] = recordPaneScrollGeometry(node, {
        top: 0,
        shouldStick: false,
      });
    }

    // Register after activation so a tab return still restores only once.
    virtualizerHandleRef.captureBeforeListUpdate = (sessionId, mountingVirtualizer) => {
      if (sessionId !== activeSession?.id || currentScrollStateKeyRef.current !== restoreKey) return;
      const ownership = peekMessageStackNativeScrollOwnership(node);
      const following = getTailFollowIntent();
      const travel = following ? readPointerTravel(node, ownership) : undefined;
      if (following && !travel) return;
      if (travel === "limit") return () => keepPaneScrollPositionPinned(node);
      // An earlier band measurement may have seen this movement before a
      // resize moved the end onto or away from the reader. The list measures
      // any subsequent reversal from that landing.
      const measured = following ? undefined : virtualizerHandleRef.current?.getUnreportedScroll?.();
      const origin = peekMessageStackVirtualizerPositionCorrection(node) ??
        readerBaseline(paneScrollPositions[restoreKey]?.top);
      if (!travel && !measured && !movedFromReaderPosition(node, origin)) {
        // A shorter range can clamp an already delivered drag. Record the
        // actual landing while the shorter DOM still proves it was clamped,
        // even if the pointer has been released and no scroll has fired.
        recordPointerLanding(node, "stationary");
        // Replacing cards above a surviving prompt can move it without
        // resizing the page. A newly mounted list does this in onListMount.
        const saved = paneScrollPositions[restoreKey];
        if (!mountingVirtualizer && saved?.queuedAnchor) {
          return () => {
            if (currentScrollStateKeyRef.current === restoreKey &&
                paneScrollPositions[restoreKey] === saved && !getTailFollowIntent()) {
              restoreMountedDetachedMessageAnchor(node, saved);
            }
          };
        }
        return;
      }
      // An ordinary marker uses scrollIntoView. Its landing can already
      // replace the queued point without an active input lease.
      if (!mountingVirtualizer && !ownership && !paneScrollPositions[restoreKey]?.queuedAnchor) return;
      // Both the queue and the physical end can shift. Resolve the
      // gesture against the outgoing content, before the append.
      const delta = measured?.deltaPx ?? (node.scrollTop - (origin ?? node.scrollTop));
      const arrival = !following && !hasNewerHistoryRef.current &&
        delta > SESSION_INPUT_MOVEMENT_EPSILON_PX &&
        (measured?.ownedArrival ?? isOwnedReaderArrival(node, ownership));
      const position: PaneScrollPosition = measured
        ? { anchor: measured.anchor, top: measured.top, shouldStick: false }
        : captureDetachedPaneScrollPosition(node);
      return () => {
        // Keep the partial drag if the shorter range puts it at the end.
        // Also retire a queued point when a drag back into the transcript
        // beats dispatch of that prompt and its pending scroll event.
        const partial = !mountingVirtualizer && !arrival && !position.queuedAnchor;
        if (partial && !paneScrollPositions[restoreKey]?.queuedAnchor && !atReaderScrollLimit(node)) return;
        // Once the landing is recorded the next native scroll has no
        // remaining delta to supersede an older Home or End request.
        if (ownership?.owner === "pointer" || ownership?.owner === "touch") {
          invalidatePendingMessageStackNavigation();
        }
        clearMessageStackVirtualizerPositionCorrection(node);
        if (arrival && followOwnedArrival(node, delta, "departure")) return;
        if (travel) detachOnNativeScroll(node, travel);
        else cancelDetachedMessageStackRestore();
        const saved = recordPaneScrollGeometry(node, { ...position, top: node.scrollTop });
        paneScrollPositions[restoreKey] = saved;
        if (partial) recordPointerLanding(node, "moved", position.top);
        if (!mountingVirtualizer) restoreMountedDetachedMessageAnchor(node, saved);
      };
    };
    virtualizerHandleRef.reconcileTailFollow = (sessionId) =>
      sessionId !== activeSession?.id || currentScrollStateKeyRef.current !== restoreKey ||
      reconcileTailFollowBeforeRepin();
    virtualizerHandleRef.capturePaneNavigation = (stage) => {
      // A new request supersedes pending Home/End, even before the target
      // page loads. A correction continues an already published jump.
      if (stage === "request") invalidatePendingMessageStackNavigation();
      const generation = messageStackNavigationGenerationRef.current;
      return () => isCurrentMessageStackNavigation(restoreKey, generation) &&
        !supersedeNavigationOnDrag(node);
    };
    virtualizerHandleRef.onBeforeMarkerScroll = (sessionId, target) => {
      if (sessionId !== activeSession?.id || currentScrollStateKeyRef.current !== restoreKey ||
          !node.contains(target)) return;
      beginMessageStackManualNavigation();
      const slot = target.getBoundingClientRect();
      const center = node.getBoundingClientRect().top + node.clientTop + node.clientHeight / 2;
      const delta = slot.top + slot.height / 2 - center;
      // Idle measurements can leave a following pane just short of the end.
      // Predict the clamped center before the first smooth scroll frame.
      const limit = node.scrollHeight - node.clientHeight;
      const staysAtEnd = limit <= 0 || (delta >= 0 && atReaderScrollLimit(node));
      const reachesEnd = delta > 0 && node.scrollTop + delta >= limit - ANCHOR_TOLERANCE_PX;
      if ((staysAtEnd || reachesEnd) && getTailFollowIntent()) return;
      takeMessageStackUserScrollAuthority(node);
      if (staysAtEnd || delta === 0 || (delta < 0 && node.scrollTop === 0)) {
        paneScrollPositions[restoreKey] = captureRecordedDetachedPaneScrollPosition(node);
        return;
      }
      // Smooth scrolling starts after the click. Keep the starting top for
      // movement detection without letting an old queued point or restore
      // take over before the first native scroll.
      paneScrollPositions[restoreKey] = recordPaneScrollGeometry(node, {
        top: node.scrollTop, shouldStick: false,
      });
    };
    virtualizerHandleRef.onMessageJump = (sessionId, anchor, wasFollowing) => {
      if (sessionId !== activeSession?.id || currentScrollStateKeyRef.current !== restoreKey) return;
      invalidatePendingMessageStackNavigation();
      if (wasFollowing && !hasNewerHistoryRef.current && atReaderScrollLimit(node)) {
        // Centering the mounted slot can go beyond the list into the queue.
        // Publish the final stack landing to both owners before native scroll.
        clearMessageStackVirtualizerPositionCorrection(node);
        resumeFollowingAtBottom(node);
        notifyMessageStackScrollWrite(node, { scrollKind: "bottom_pin" });
        return;
      }
      if (getTailFollowIntent() && atReaderScrollLimit(node)) {
        keepPaneScrollPositionPinned(node);
        return;
      }
      takeMessageStackUserScrollAuthority(node);
      if (anchor === undefined) {
        // Native centering refined the virtualizer's jump. Share the actual
        // landing with the list before a measurement or tab change can win.
        adoptReachablePosition(node);
        return;
      }
      paneScrollPositions[restoreKey] = recordPaneScrollGeometry(node, {
        anchor: anchor ?? undefined, shouldStick: false, top: node.scrollTop,
      });
    };
    virtualizerHandleRef.onListMount = (sessionId) => {
      if (sessionId !== activeSession?.id || currentScrollStateKeyRef.current !== restoreKey ||
          getTailFollowIntent()) return;
      const saved = paneScrollPositions[restoreKey];
      if (saved?.queuedAnchor) {
        restoreMountedDetachedMessageAnchor(node, saved);
        return;
      }
      if (!saved?.anchor) return;
      if (adoptMovedReader(node, saved.top)) return;
      pendingReaderRestoreRef.current ??= {
        anchor: saved.anchor, key: restoreKey, handle: null, accepted: false,
      };
      retryDetachedReaderRestore();
    };
    virtualizerHandleRef.hasQueuedReader = (sessionId) => {
      if (sessionId !== activeSession?.id || currentScrollStateKeyRef.current !== restoreKey) return false;
      const saved = paneScrollPositions[restoreKey];
      return !!saved?.queuedAnchor && !getTailFollowIntent() &&
        !!findQueuedSlot(node, saved.queuedAnchor.itemKey);
    };
    virtualizerHandleRef.getPendingRestoreMessageId = () => {
      const pending = pendingReaderRestoreRef.current;
      if (pending?.key === restoreKey && !pending.accepted && pending.handle &&
          pending.handle === virtualizerHandleRef.current &&
          pending.navigationGeneration === pending.handle.getUserScrollGeneration()) {
        return pending.anchor.messageId;
      }
    };
    return () => {
      virtualizerHandleRef.getPendingRestoreMessageId = undefined;
      virtualizerHandleRef.hasQueuedReader = undefined;
      virtualizerHandleRef.captureBeforeListUpdate = undefined;
      virtualizerHandleRef.reconcileTailFollow = undefined;
      virtualizerHandleRef.capturePaneNavigation = undefined;
      virtualizerHandleRef.onMessageJump = undefined;
      virtualizerHandleRef.onBeforeMarkerScroll = undefined;
      virtualizerHandleRef.onListMount = undefined;
      // The next tab reuses the same node, but never its queued correction.
      clearMessageStackVirtualizerPositionCorrection(node);
      restoreCleanup?.();
      cancelDetachedMessageStackRestore(restoreKey);
    };
  }, [
    activeSession?.id,
    defaultScrollToBottom,
    isSessionTabActive,
    paneViewMode,
    scrollStateKey,
  ]);

  // Parent history publication may precede the deferred child commit. Observe
  // both; neither raw scroll convergence nor session identity proves that the
  // requested message has mounted at its saved viewport offset.
  useLayoutEffect(() => {
    detachedScrollRestoreController.flushPendingCollapse();
    retryDetachedReaderRestore();
  });

  function scrollToSessionSearchMatch(node: HTMLElement) {
    if (node.closest(".queue-status-list")) {
      // Reveal the match inside the composer-adjacent notices without detaching the transcript.
      const highlight = node.querySelector<HTMLElement>("mark.search-highlight.is-active");
      (highlight ?? node).scrollIntoView({ block: "nearest", behavior: "auto" });
      return;
    }
    setTailFollowIntent(false);
    node.scrollIntoView({
      block: "center",
      behavior: "auto",
    });

    const container = messageStackRef.current;
    if (!container) {
      return;
    }
    notifyMessageStackScrollWrite(container);

    paneScrollPositions[scrollStateKey] = recordPaneScrollGeometry(container, {
      top: container.scrollTop,
      shouldStick: false,
    });
    setNewResponseIndicator(scrollStateKey, false);
  }

  useLayoutEffect(() => {
    if (!hasSessionFindQuery || !activeSessionSearchMatch) {
      pendingPromptSearchMountRef.current = null;
      return;
    }

    const { itemKey, itemKind } = activeSessionSearchMatch;
    const node = sessionSearchItemRefsRef.current[itemKey];
    const pending = pendingPromptSearchMountRef.current;
    if (
      pending?.itemKey === itemKey &&
      pending.scopeKey === scrollStateKey &&
      (!node || !isCurrentMessageStackNavigation(pending.scopeKey, pending.navigationGeneration))
    ) {
      // A refreshed transcript may recreate the same match. Keep its original
      // navigation generation so a newer transcript action still supersedes it.
      return;
    }

    pendingPromptSearchMountRef.current = null;
    cancelDetachedMessageStackRestore();

    if (node) {
      scrollToSessionSearchMatch(node);
    } else if (itemKind === "pendingPrompt") {
      // A delayed delivery row can mount without another selection or pane render.
      pendingPromptSearchMountRef.current = {
        itemKey,
        scopeKey: scrollStateKey,
        navigationGeneration: messageStackNavigationGenerationRef.current,
      };
    }
  }, [
    activeSessionSearchMatch,
    hasSessionFindQuery,
    paneScrollPositions,
    scrollStateKey,
  ]);

  useLayoutEffect(() => {
    if (!activeSession || !isSessionTabActive) {
      return;
    }
    if (deferContentScrollEffects) {
      return;
    }

    const previousSignature = paneContentSignatures[scrollStateKey];
    const previousMessageContentSignature =
      paneMessageContentSignatures[scrollStateKey];
    if (previousSignature === visibleContentSignature) {
      return;
    }
    paneContentSignatures[scrollStateKey] = visibleContentSignature;
    paneMessageContentSignatures[scrollStateKey] =
      visibleMessageContentSignature;
    const latestTurnContentTransition =
      latestTurnContentTransitionByKeyRef.current[scrollStateKey];
    delete latestTurnContentTransitionByKeyRef.current[scrollStateKey];
    if (previousSignature === undefined) {
      // The layout-phase restore above owns first activation. Repeating it
      // here after paint creates a second scroll authority and can overwrite a
      // detached position restored during the same commit.
      return;
    }

    const contentTransitionKind =
      paneViewMode === "session"
        ? classifyTurnContentTransition({
            currentMessageContentSignature: visibleMessageContentSignature,
            previousMessageContentSignature,
            showWaitingIndicator,
            transition: latestTurnContentTransition,
          })
        : "live";
    if (
      hasSessionFindQuery &&
      contentTransitionKind !== "residentHistoryOnly"
    ) {
      setTailFollowIntent(false);
      if (paneViewMode === "session") {
        setNewResponseIndicator(
          scrollStateKey,
          true,
          contentTransitionKind === "pendingPromptsAdvanced" ||
            visibleLastMessageAuthor !== "assistant"
            ? "activity"
            : "response",
        );
      }
      return;
    }
    if (contentTransitionKind === "residentHistoryOnly") {
      // Loading or trimming an older resident prefix is a consequence of the
      // user's scroll, not unseen live-tail activity. The broad conversation
      // signature must still advance, but it must not arm the popup or repin
      // the viewport that initiated the history reveal.
      return;
    }

    const onlyPendingPromptsChanged =
      paneViewMode === "session" &&
      showWaitingIndicator &&
      previousMessageContentSignature === visibleMessageContentSignature;
    const shouldScroll = reconcileTailFollowBeforeRepin();
    if (contentTransitionKind === "pendingPromptsAdvanced" || onlyPendingPromptsChanged) {
      if (shouldScroll) {
        setNewResponseIndicator(scrollStateKey, false);
        repinAttachedLiveContentBeforePaint();
        return;
      }
      setNewResponseIndicator(scrollStateKey, true, "activity");
      return;
    }

    if (!shouldScroll) {
      if (paneViewMode === "session") {
        setNewResponseIndicator(
          scrollStateKey,
          true,
          visibleLastMessageAuthor === "assistant" ? "response" : "activity",
        );
      }
      return;
    }

    setNewResponseIndicator(scrollStateKey, false);
    repinAttachedLiveContentBeforePaint();
    return;
  }, [
    activeSession?.id,
    deferContentScrollEffects,
    hasSessionFindQuery,
    isSessionTabActive,
    paneViewMode,
    scrollStateKey,
    showWaitingIndicator,
    visibleContentSignature,
    visibleLastMessageAuthor,
    visibleMessageContentSignature,
  ]);

  useLayoutEffect(() => {
    if (
      !pendingScrollToBottomRequest ||
      !isActive ||
      paneViewMode !== "session" ||
      activeSession?.id !== pendingScrollToBottomRequest.sessionId
    ) {
      return;
    }

    const requestToken = pendingScrollToBottomRequest.token;
    const shouldReattach = pendingScrollToBottomRequest.reattach === true;
    if (shouldReattach && !reconcileTailFollowBeforeRepin()) {
      // Resuming an agent turn is new activity, not explicit navigation. Keep
      // a reader's detached viewport fixed and let the indicator offer the
      // deliberate jump back to the live tail.
      setNewResponseIndicator(scrollStateKey, true, "activity");
      onScrollToBottomRequestHandled(requestToken);
      return undefined;
    }
    const node = messageStackRef.current;
    if (shouldReattach) {
      // The reader is already attached. Preserve that ownership before the
      // first frame so waiting/working state and early output cannot race ahead
      // of the continuous live-tail follow.
      setTailFollowIntent(true);
      paneScrollPositions[scrollStateKey] = node
        ? recordPaneScrollGeometry(node, {
            top: Number.MAX_SAFE_INTEGER,
            shouldStick: true,
          })
        : {
            top: Number.MAX_SAFE_INTEGER,
            shouldStick: true,
          };
      setNewResponseIndicator(scrollStateKey, false);
    }
    if (node?.querySelector(".virtualized-message-list")) {
      scrollMessageStackToBoundary("bottom");
      onScrollToBottomRequestHandled(requestToken);
      return undefined;
    }

    if (shouldReattach) {
      beginPaneProgrammaticBottomFollow();
    }
    return scheduleSettledScrollToBottom("auto", {
      ...(shouldReattach
        ? {
            // Approval can append a large command/result card while the
            // velocity-bounded follow is converging. Match the live-flow
            // budget so the controller cannot stop visibly short of bottom.
            maxAttempts: 60,
            minAttempts: 4,
            scrollKind: "bottom_follow" as const,
          }
        : {}),
      onComplete: () => {
        onScrollToBottomRequestHandled(requestToken);
      },
    });
  }, [
    activeSession?.id,
    isActive,
    onScrollToBottomRequestHandled,
    paneViewMode,
    pendingScrollToBottomRequest,
    scrollStateKey,
  ]);

  useLayoutEffect(() => {
    if (!isSending || paneViewMode !== "session") {
      return;
    }

    // The accepted composer submit explicitly requests FOLLOW. This status
    // effect follows the tab's recorded intent, including after a tab switch
    // (unvisited tabs default to FOLLOW). Newer reader input takes precedence:
    // a sending-status change alone must never reattach a detached reader.
    return followLatestMessageForPromptSend();
  }, [isSending, paneViewMode, scrollStateKey]);

  // Check after this commit's restore/append effects have resolved their DOM
  // geometry, never against a saved scroll target or a different tab's layout.
  useLayoutEffect(() => {
    if (newResponseIndicatorKind !== null) {
      clearSeenTailIndicator();
    }
  });

  return {
    beginOverviewNavigation,
    beginSearchNavigation,
    captureDetachedMessageStackPosition,
    handleConversationSearchItemMount,
    handleMessageStackFocusCapture,
    handleMessageStackScroll,
    handleMessageStackTouchStart,
    handleMessageStackUserScrollIntent,
    liveTailPinned,
    messageStackRef,
    newResponseIndicatorLabel,
    scrollMessageStackByPage,
    scrollMessageStackToBoundary,
    scrollSessionMessageStackByPageJump,
    showNewResponseIndicator,
    virtualizerHandleRef,
  };
}

function isNestedEditablePageKeyTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) {
    return false;
  }

  if (
    target instanceof HTMLTextAreaElement ||
    target instanceof HTMLInputElement ||
    target instanceof HTMLSelectElement
  ) {
    return true;
  }

  return (
    target.isContentEditable ||
    target.contentEditable === "true" ||
    target.getAttribute("contenteditable") === "" ||
    target.getAttribute("contenteditable") === "true"
  );
}

function isBodyTargetedMessageStackKeyboardEvent(event: KeyboardEvent) {
  return (
    event.target === document ||
    event.target === document.body ||
    event.target === document.documentElement
  );
}
