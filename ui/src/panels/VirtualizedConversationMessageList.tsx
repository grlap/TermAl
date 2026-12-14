// Virtualized conversation rendering for an agent session.
//
// The model here is intentionally simple:
// - mounted page bands are real DOM and own the live scroll experience
// - only unseen pages above/below the mounted band are virtual space
// - page measurements may refine unseen spacers, but anchor preservation keeps
//   the currently visible DOM band stable while that virtual space catches up

import {
  useCallback,
  useEffect,
  useInsertionEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type RefObject,
} from "react";
import { flushSync } from "react-dom";
import { isExpandedPromptOpen } from "../ExpandedPromptPanel";
import { captureQueuedAnchor } from "../session-pane-detached-restore";
import {
  ANCHOR_TOLERANCE_PX,
  MESSAGE_STACK_BOTTOM_FOLLOW_SCROLL_MS,
  clearMessageStackVirtualizerPositionCorrection,
  markMessageStackVirtualizerPositionCorrection,
  notifyMessageStackReaderLanding,
  notifyMessageStackReaderMovement,
  peekMessageStackVirtualizerPositionCorrection,
  recordMessageStackPassiveClamp,
  notifyMessageStackNavigationStart,
  requestMessageStackBottomRepin,
  requestMessageStackReaderArrival,
  writeMessageStackScrollTopImmediately,
} from "../message-stack-scroll-sync";
import {
  DEFERRED_RENDER_RESUME_EVENT,
  DEFERRED_RENDER_SUSPENDED_ATTRIBUTE,
} from "../deferred-render";
import {
  DEFAULT_VIRTUALIZED_VIEWPORT_HEIGHT,
  clampVirtualizedViewportScrollTop,
  findVirtualizedMessageRange,
  isScrollContainerNearBottom,
  resolveEstimatedConversationMessageHeight,
  type EstimatedMessageHeightEntry,
} from "./conversation-virtualization";
import {
  atReaderScrollLimit,
  buildMessagePages,
  buildPageEstimateCacheKey,
  buildPageLayout,
  captureFirstVisibleMountedMessageAnchor,
  classifyMountedMessageAnchorClamp,
  estimateMessageOffsetWithinPage,
  estimatePageHeight,
  findMountedMessageSlotById,
  isAnchorImage,
  matchingReaderMovement,
  measureMountedAnchorRestore,
  measureMountedAnchorTarget,
  messageAnchorPointWasRemoved,
  movedFromReaderPosition,
  pagePreservesMountedMeasurement,
  pageMatchesMeasurement,
  resolvePageCoverageHeight,
  resolveRenderedPageCoverageHeight,
  retainMeasuredReaderAnchor,
  type EstimatedPageHeightEntry,
  type MessageLocation,
  type PageMeasurementIdentity,
  type PendingVisibleMessageAnchor,
  type VirtualizedRange,
  type VisibleMessageAnchor,
} from "./virtualized-conversation-measurement";
import {
  ACTIVE_MOUNTED_EXTRA_PAGES_BELOW,
  ACTIVE_MOUNTED_RESERVE_ABOVE_VIEWPORTS,
  ACTIVE_MOUNTED_RESERVE_BELOW_VIEWPORTS,
  ACTIVE_VIEWPORT_STARTUP_RESYNC_FRAMES,
  BOTTOM_BOUNDARY_REVEAL_DELAY_MS,
  BOTTOM_BOUNDARY_REVEAL_SETTLE_FRAMES,
  BOUNDARY_SEEK_MOUNTED_RESERVE_ABOVE_VIEWPORTS,
  BOUNDARY_SEEK_MOUNTED_RESERVE_BELOW_VIEWPORTS,
  DEFERRED_HEAVY_ACTIVATION_COOLDOWN_MS,
  POST_ACTIVATION_ESTIMATED_BOTTOM_MIN_PAGES,
  VIRTUALIZED_USER_SCROLL_ADJUSTMENT_COOLDOWN_MS,
  rangesEqual,
  resolvePrependedMessageCount,
  resolveVirtualizedScrollWriteTarget,
  shouldCollapseIncrementalMountedRange,
} from "./virtualized-conversation-controller";
import { useVirtualizedConversationHandle } from "./virtualized-conversation-handle";
import { useVirtualizedConversationDeferredBottomRestore } from "./virtualized-conversation-deferred-bottom-restore";
import {
  mountedPrependRestoreIsCurrent,
  resolveRenderedMountedPageRange,
  type MountedPrependRestore,
  useVirtualizedConversationMountedRangeEffects,
} from "./virtualized-conversation-mounted-range";
import { useVirtualizedConversationPageHeightChange } from "./virtualized-conversation-page-heights";
import {
  mountedRangeForPrependedReader,
  PrependScrollSnapshot,
  useVirtualizedConversationPrependEffects,
} from "./virtualized-conversation-prepend";
import { MeasuredPageBand } from "./virtualized-conversation-rendering";
import {
  useVirtualizedConversationScrollEvents,
  type PendingPrependNativeReflow,
} from "./virtualized-conversation-scroll-events";
import { useCommittedRef } from "./use-committed-ref";
import { useStableEvent } from "./use-stable-event";
import { withHistoryExtent } from "./conversation-history-scroll-geometry";
import type {
  BoundCodexAppRequestSubmitHandler,
  BoundMcpElicitationSubmitHandler,
  BoundUserInputSubmitHandler,
  CodexAppRequestSubmitHandler,
  McpElicitationSubmitHandler,
  MessageWindowSnapshot,
  RenderMessageCard,
  UserScrollKind,
  DeferredViewportAnchor,
  VirtualizedConversationJumpOptions,
  VirtualizedConversationLayoutMessage,
  VirtualizedConversationLayoutSnapshot,
  VirtualizedConversationMessageListHandleRef,
  VirtualizedConversationViewportSnapshot,
} from "./virtualized-conversation-types";
import type {
  ApprovalDecision,
  JsonValue,
  McpElicitationAction,
  Message,
} from "../types";

const EMPTY_MATCHED_ITEM_KEYS = new Set<string>();
const EMPTY_PENDING_USER_INPUT_MESSAGE_IDS = new Set<string>();

export function retainLatestVisibleMessageAnchor(
  current: VisibleMessageAnchor | null,
  captured: VisibleMessageAnchor | null,
) {
  return captured ?? current;
}

export function VirtualizedConversationMessageList({
  isActive,
  renderMessageCard,
  sessionId,
  messageStartIndex = 0,
  historyBeforePx = 0,
  historyAfterPx = 0,
  historyPrefixCorrectionPending = false,
  messages,
  scrollContainerRef,
  tailFollowIntent = false,
  tailFollowIntentIsAuthoritative = false,
  conversationSearchQuery = "",
  conversationSearchMatchedItemKeys = EMPTY_MATCHED_ITEM_KEYS,
  conversationSearchActiveItemKey = null,
  onConversationSearchItemMount = () => {},
  preferInitialEstimatedBottomViewport = false,
  virtualizerHandleRef,
  onApprovalDecision,
  onUserInputSubmit,
  pendingUserInputMessageIds = EMPTY_PENDING_USER_INPUT_MESSAGE_IDS,
  onMcpElicitationSubmit,
  onCodexAppRequestSubmit,
}: {
  isActive: boolean;
  renderMessageCard: RenderMessageCard;
  sessionId: string;
  messageStartIndex?: number;
  historyBeforePx?: number;
  historyAfterPx?: number;
  historyPrefixCorrectionPending?: boolean;
  messages: Message[];
  scrollContainerRef: RefObject<HTMLElement | null>;
  tailFollowIntent?: boolean;
  tailFollowIntentIsAuthoritative?: boolean;
  conversationSearchQuery?: string;
  conversationSearchMatchedItemKeys?: ReadonlySet<string>;
  conversationSearchActiveItemKey?: string | null;
  onConversationSearchItemMount?: (
    itemKey: string,
    node: HTMLElement | null,
  ) => void;
  preferInitialEstimatedBottomViewport?: boolean;
  virtualizerHandleRef?: VirtualizedConversationMessageListHandleRef;
  onApprovalDecision: (
    sessionId: string,
    messageId: string,
    decision: ApprovalDecision,
  ) => void;
  onUserInputSubmit: BoundUserInputSubmitHandler;
  pendingUserInputMessageIds?: ReadonlySet<string>;
  onMcpElicitationSubmit: McpElicitationSubmitHandler;
  onCodexAppRequestSubmit: CodexAppRequestSubmitHandler;
}) {
  const hasConversationSearch = conversationSearchQuery.trim().length > 0;
  const activeConversationSearchMessageId =
    conversationSearchActiveItemKey?.startsWith("message:")
      ? conversationSearchActiveItemKey.slice("message:".length)
      : null;
  const activeConversationSearchPinKey = useMemo(() => {
    const trimmedQuery = conversationSearchQuery.trim();
    if (
      trimmedQuery.length === 0 ||
      activeConversationSearchMessageId === null
    ) {
      return null;
    }

    return JSON.stringify([
      sessionId,
      activeConversationSearchMessageId,
      trimmedQuery,
    ]);
  }, [activeConversationSearchMessageId, conversationSearchQuery, sessionId]);
  const activeConversationSearchPositionKey =
    activeConversationSearchMessageId === null
      ? null
      : JSON.stringify([sessionId, activeConversationSearchMessageId]);

  const pageHeightsRef = useRef<Record<string, number>>({});
  const measuredPageIdentityRef = useRef<
    Record<string, PageMeasurementIdentity>
  >({});
  const estimatedPageHeightsRef = useRef<
    Record<string, EstimatedPageHeightEntry>
  >({});
  const estimatedMessageHeightsRef = useRef<
    WeakMap<Message, EstimatedMessageHeightEntry>
  >(new WeakMap());
  const shouldKeepBottomAfterLayoutRef = useRef(false);
  // An append can replace the short list without a tab activation or
  // scroll event. Respect the pane's intent from the first measurement,
  // so the mount captures the visible reader instead of seeking the tail.
  const isDetachedFromBottomRef = useRef(tailFollowIntentIsAuthoritative && !tailFollowIntent);
  const tailFollowIntentRef = useCommittedRef(tailFollowIntent);
  const tailFollowIntentIsAuthoritativeRef = useCommittedRef(
    tailFollowIntentIsAuthoritative,
  );
  const skipNextMountedPrependRestoreRef = useRef(false);
  const lastPinnedConversationSearchPositionKeyRef = useRef<string | null>(
    null,
  );
  const activeConversationSearchPositionKeyRef = useCommittedRef(
    activeConversationSearchPositionKey,
  );
  const lastUserScrollInputTimeRef = useRef(Number.NEGATIVE_INFINITY);
  const lastUserScrollKindRef = useRef<UserScrollKind>(null);
  const pendingAggressiveIdleCompactionRef = useRef(false);
  const lastNativeScrollTopRef = useRef(0);
  const lastNativeScrollHeightRef = useRef(0);
  const lastNativeClientHeightRef = useRef(0);
  const userScrollGenerationRef = useRef(0);
  const lastNavigationGenerationRef = useRef(0);
  const pendingPrependNativeReflowRef =
    useRef<PendingPrependNativeReflow | null>(null);
  const pendingProgrammaticScrollTopRef = useRef<number | null>(null);
  const pendingMountedPrependRestoreRef =
    useRef<MountedPrependRestore | null>(null);
  const pendingDeferredLayoutAnchorRef = useRef<DeferredViewportAnchor | null>(null);
  const pendingDeferredLayoutTimerRef = useRef<number | null>(null);
  const pendingIdleCompactionTimerRef = useRef<number | null>(null);
  const pendingBottomBoundaryRevealFrameRef = useRef<number | null>(null);
  const pendingBottomBoundaryRevealNodeRef = useRef<HTMLElement | null>(null);
  const bottomBoundaryRevealGenerationRef = useRef(0);
  const pendingDeferredRenderResumeTimerRef = useRef<number | null>(null);
  const pendingDeferredRenderSuspendedNodeRef = useRef<HTMLElement | null>(
    null,
  );
  const pendingProgrammaticViewportSyncRef = useRef(false);
  const previousMessageWindowRef = useRef<MessageWindowSnapshot>({
    ids: messages.map((message) => message.id),
    sessionId,
  });
  const isMessagePrependCommit =
    resolvePrependedMessageCount(
      previousMessageWindowRef.current,
      messages,
      sessionId,
    ) !== null;
  const isMessagePrependCommitRef = useCommittedRef(isMessagePrependCommit);
  const latestVisibleMessageAnchorRef = useRef<VisibleMessageAnchor | null>(
    null,
  );
  const pendingPrependedMessageAnchorRef =
    useRef<PendingVisibleMessageAnchor | null>(null);
  const pendingPrependedTopBoundaryRef = useRef(false);
  const pendingPrependedBottomGapRef = useRef<number | null>(null);
  // Deadline until which a programmatic `bottom_follow` smooth-scroll can
  // claim native scroll ticks. User gestures reset it to negative infinity.
  const pendingProgrammaticBottomFollowUntilRef = useRef(
    Number.NEGATIVE_INFINITY,
  );
  // A marker/search command can fall back to browser-owned smooth
  // scrollIntoView. Its native upward frames are programmatic even though the
  // command advanced the user-navigation generation first.
  const pendingProgrammaticNavigationUntilRef = useRef(
    Number.NEGATIVE_INFINITY,
  );
  const pendingBottomBoundarySeekRef = useRef(false);
  const renderedListRef = useRef<HTMLDivElement | null>(null);
  const hasUserScrollInteractionRef = useRef(false);
  const [viewport, setViewport] = useState({
    height: DEFAULT_VIRTUALIZED_VIEWPORT_HEIGHT,
    scrollTop: 0,
    width: 0,
  });
  const [layoutVersion, setLayoutVersion] = useState(0);
  const [scrollIdleVersion, setScrollIdleVersion] = useState(0);
  const [bottomBoundarySeekVersion, setBottomBoundarySeekVersion] = useState(0);
  const [
    releasedConversationSearchPositionKey,
    setReleasedConversationSearchPositionKey,
  ] = useState<string | null>(null);
  const [hasUserScrollInteraction, setHasUserScrollInteractionState] =
    useState(false);
  const [isMeasuringPostActivation, setIsMeasuringPostActivation] = useState(
    () => isActive && messages.length > 0,
  );
  const isMeasuringPostActivationRef = useCommittedRef(isMeasuringPostActivation);
  const activationCoverageUntilRef = useRef(Number.NEGATIVE_INFINITY);
  useInsertionEffect(() => {
    // Bound the reservation independently of reveal/measurement callbacks:
    // those can be delayed or abandoned when their scroll container changes.
    // Only a new activation starts a lease, never another output append.
    activationCoverageUntilRef.current = isActive
      ? performance.now() + BOTTOM_BOUNDARY_REVEAL_DELAY_MS
      : Number.NEGATIVE_INFINITY;
    return () => {
      activationCoverageUntilRef.current = Number.NEGATIVE_INFINITY;
    };
  }, [isActive, sessionId]);
  const [isBottomBoundaryRevealPending, setIsBottomBoundaryRevealPending] =
    useState(false);
  const [bottomBoundaryRevealToken, setBottomBoundaryRevealToken] = useState(0);
  const previousIsActiveRef = useRef(isActive);

  const setHasUserScrollInteraction = useCallback((nextValue: boolean) => {
    hasUserScrollInteractionRef.current = nextValue;
    setHasUserScrollInteractionState((current) =>
      current === nextValue ? current : nextValue,
    );
  }, []);

  useLayoutEffect(() => {
    if (!isActive || !tailFollowIntent) {
      return;
    }

    // The first measured band can pin the bottom before the pane layout
    // effect sees a drag on the outgoing ordinary list.
    const follow = virtualizerHandleRef?.reconcileTailFollow?.(sessionId) ?? true;
    shouldKeepBottomAfterLayoutRef.current = follow;
    isDetachedFromBottomRef.current = !follow;
  }, [isActive, sessionId, tailFollowIntent, virtualizerHandleRef]);
  // Search navigation keeps the active result's page band mounted until the
  // reader takes control. `activeConversationSearchPinKey` includes the query
  // text so a live, unreleased selection can re-arm its mounted page band as
  // matching changes. `activeConversationSearchPositionKey` is only
  // session+message; it gates user-scroll release and scroll repositioning so
  // refining the same match does not yank the viewport or remount an offscreen
  // search band after the reader has scrolled away. Both keys are JSON encoded
  // to avoid separator assumptions across tuple fields.
  const releaseConversationSearchPinForUserScroll = useCallback(() => {
    const positionKey = activeConversationSearchPositionKeyRef.current;
    if (positionKey === null) {
      return;
    }

    setReleasedConversationSearchPositionKey((current) =>
      current === positionKey ? current : positionKey,
    );
  }, []);

  useEffect(() => {
    setReleasedConversationSearchPositionKey((current) =>
      current !== null && current !== activeConversationSearchPositionKey
        ? null
        : current,
    );
  }, [activeConversationSearchPositionKey]);

  const syncViewportFromScrollNode = useCallback((node: HTMLElement) => {
    const nextState = {
      height:
        node.clientHeight > 0
          ? node.clientHeight
          : DEFAULT_VIRTUALIZED_VIEWPORT_HEIGHT,
      scrollTop: node.scrollTop,
      width: node.clientWidth > 0 ? node.clientWidth : 0,
    };
    setViewport((current) =>
      current.height === nextState.height &&
      current.scrollTop === nextState.scrollTop &&
      current.width === nextState.width
        ? current
        : nextState,
    );
  }, []);

  const writeScrollTopAndSyncViewport = useCallback(
    (
      node: HTMLElement,
      nextScrollTop: number,
      options: {
        intent?: "bottom" | "mounted-range" | "position" | "anchor";
        preservedAnchor?: VisibleMessageAnchor | null;
      } = {},
    ) => {
      const requestedScrollTop = Number.isFinite(nextScrollTop)
        ? Math.max(nextScrollTop, 0)
        : 0;
      const realDomBottom = Math.max(
        node.scrollHeight - node.clientHeight,
        0,
      );
      if (
        options.intent === "bottom" &&
        ((tailFollowIntentIsAuthoritativeRef.current &&
          !tailFollowIntentRef.current) ||
          isDetachedFromBottomRef.current ||
          hasUserScrollInteractionRef.current)
      ) {
        // Delayed mount/measurement work may have captured a literal bottom
        // before pane-owned position restoration detached this session. The
        // current scroll authority wins: bottom intent becomes a no-op rather
        // than replaying that stale literal over the restored position.
        syncViewportFromScrollNode(node);
        return;
      }
      if (
        options.intent === "mounted-range" &&
        tailFollowIntentIsAuthoritativeRef.current &&
        !tailFollowIntentRef.current &&
        !hasUserScrollInteractionRef.current
      ) {
        // Pane-owned restoration has already established the detached
        // session's absolute position. A mounted-band correction captured
        // during that rebuild is derived from provisional DOM height, not
        // fresh reader input, so it must not overwrite the saved position.
        syncViewportFromScrollNode(node);
        return;
      }
      // Anchor and mounted-band restores are captured before React commits the
      // next layout. If the pane re-enters bottom-follow before that delayed
      // restore executes, its captured target is stale. Resolve authority at
      // write time: while pinned, the only valid target is the current DOM
      // bottom. Search, history, and real user navigation clear these refs
      // synchronously before requesting their own target.
      const targetScrollTop =
        options.intent === "bottom"
          ? realDomBottom
          : resolveVirtualizedScrollWriteTarget({
              hasUserScrollInteraction: hasUserScrollInteractionRef.current,
              isDetachedFromBottom: isDetachedFromBottomRef.current,
              realDomBottom,
              requestedScrollTop,
              shouldKeepBottom: shouldKeepBottomAfterLayoutRef.current,
            });
      const before = node.scrollTop;
      const delta = Math.abs(before - targetScrollTop);
      if (options.intent === "anchor" ? delta > ANCHOR_TOLERANCE_PX : delta >= 1) {
        const reader = latestVisibleMessageAnchorRef.current;
        const measuredCorrection = options.intent === "anchor" || options.intent === "mounted-range";
        const movement = measuredCorrection && isDetachedFromBottomRef.current ? reader?.unreportedScroll : undefined;
        const measured = matchingReaderMovement(node, movement);
        if (measured?.ownedArrival && requestMessageStackReaderArrival(node, measured.deltaPx)) return;
        writeMessageStackScrollTopImmediately(node, targetScrollTop);
        const landedTop = node.scrollTop;
        pendingProgrammaticScrollTopRef.current = landedTop;
        if (options.intent !== "bottom") {
          markMessageStackVirtualizerPositionCorrection(node, landedTop);
          const anchor = options.preservedAnchor;
          // Offsetting slot resizes can leave the page height unchanged.
          // A clamped write then has no layout commit or reader scroll to
          // arm the retry. Keep the measured point, including a recent move.
          let clampedPoint: VisibleMessageAnchor | null = null;
          if (
            anchor && isDetachedFromBottomRef.current && !pendingDeferredLayoutAnchorRef.current &&
            (!reader?.unreportedScroll || reader === anchor) &&
            targetScrollTop - landedTop > ANCHOR_TOLERANCE_PX
          ) {
            const clamp = classifyMountedMessageAnchorClamp(renderedListRef.current, node, anchor, landedTop);
            if (clamp?.kind === "clamped") {
              clampedPoint = { messageId: anchor.messageId, viewportOffsetPx: anchor.viewportOffsetPx };
              pendingDeferredLayoutAnchorRef.current = retainMeasuredReaderAnchor(null, clampedPoint, clamp.slotTop);
            }
          }
          if (movement) {
            // A prior measurement already saw the reader move. Publish that
            // movement before the correction masks it from the pane.
            const adopted = clampedPoint ?? captureFirstVisibleMountedMessageAnchor(renderedListRef.current, node);
            latestVisibleMessageAnchorRef.current = adopted;
            notifyMessageStackReaderMovement(node, adopted, measured ? undefined : before - movement.top);
          } else if (reader?.unreportedScroll) {
            latestVisibleMessageAnchorRef.current = { ...reader, unreportedScroll: undefined };
          } else if (anchor && !anchor.predictedFromWheel && isDetachedFromBottomRef.current) {
            const pending = pendingDeferredLayoutAnchorRef.current;
            if (pending && pending.isCurrent?.() !== false) {
              notifyMessageStackReaderLanding(node, pending, "limited");
            } else {
              notifyMessageStackReaderLanding(node, anchor, "corrected");
            }
          }
        }
      }
      syncViewportFromScrollNode(node);
    },
    [syncViewportFromScrollNode],
  );

  const bumpLayoutVersion = useCallback(() => {
    setLayoutVersion((current) => current + 1);
  }, []);

  const {
    clear: clearPendingDeferredBottomRestore,
    isPending: isPendingDeferredBottomRestore,
    scheduleLayoutVersion: scheduleDeferredBottomRestoreLayoutVersion,
  } = useVirtualizedConversationDeferredBottomRestore({ bumpLayoutVersion });

  const clearPendingDeferredLayoutTimer = useCallback(() => {
    if (pendingDeferredLayoutTimerRef.current !== null) {
      window.clearTimeout(pendingDeferredLayoutTimerRef.current);
      pendingDeferredLayoutTimerRef.current = null;
    }
  }, []);
  const clearPendingIdleCompactionTimer = useCallback(() => {
    if (pendingIdleCompactionTimerRef.current !== null) {
      window.clearTimeout(pendingIdleCompactionTimerRef.current);
      pendingIdleCompactionTimerRef.current = null;
    }
  }, []);
  const clearPendingDeferredRenderResumeTimer = useCallback(() => {
    if (pendingDeferredRenderResumeTimerRef.current !== null) {
      window.clearTimeout(pendingDeferredRenderResumeTimerRef.current);
      pendingDeferredRenderResumeTimerRef.current = null;
    }
  }, []);
  const resumeDeferredRenderActivation = useCallback(() => {
    clearPendingDeferredRenderResumeTimer();
    const node = pendingDeferredRenderSuspendedNodeRef.current;
    if (!node) {
      return;
    }
    pendingDeferredRenderSuspendedNodeRef.current = null;
    node.removeAttribute(DEFERRED_RENDER_SUSPENDED_ATTRIBUTE);
    node.dispatchEvent(new Event(DEFERRED_RENDER_RESUME_EVENT));
  }, [clearPendingDeferredRenderResumeTimer]);
  const suspendDeferredRenderActivation = useCallback(
    (node: HTMLElement) => {
      if (scrollContainerRef.current !== node) {
        return;
      }
      clearPendingDeferredRenderResumeTimer();
      pendingDeferredRenderSuspendedNodeRef.current = node;
      node.setAttribute(DEFERRED_RENDER_SUSPENDED_ATTRIBUTE, "true");
      pendingDeferredRenderResumeTimerRef.current = window.setTimeout(() => {
        resumeDeferredRenderActivation();
      }, DEFERRED_HEAVY_ACTIVATION_COOLDOWN_MS);
    },
    [
      clearPendingDeferredRenderResumeTimer,
      resumeDeferredRenderActivation,
      scrollContainerRef,
    ],
  );
  const clearPendingBottomBoundaryRevealFrame = useCallback(() => {
    // A frame or timer may already be dequeued when cancellation runs. Move
    // the generation synchronously so those stale callbacks can prove that
    // they no longer own the shared scroll container before writing.
    bottomBoundaryRevealGenerationRef.current += 1;
    if (pendingBottomBoundaryRevealFrameRef.current !== null) {
      window.cancelAnimationFrame(pendingBottomBoundaryRevealFrameRef.current);
      pendingBottomBoundaryRevealFrameRef.current = null;
    }
    if (pendingBottomBoundaryRevealNodeRef.current) {
      delete pendingBottomBoundaryRevealNodeRef.current.dataset
        .virtualizedBottomBoundaryReveal;
      pendingBottomBoundaryRevealNodeRef.current = null;
    }
  }, []);
  const finishPostActivationMeasuring = useCallback(() => {
    bottomBoundaryRevealGenerationRef.current += 1;
    renderedListRef.current?.classList.remove("is-measuring-post-activation");
    if (pendingBottomBoundaryRevealNodeRef.current) {
      delete pendingBottomBoundaryRevealNodeRef.current.dataset
        .virtualizedBottomBoundaryReveal;
      pendingBottomBoundaryRevealNodeRef.current = null;
    }
    setIsMeasuringPostActivation(false);
    setIsBottomBoundaryRevealPending(false);
  }, []);
  const scheduleIdleMountedRangeCompaction = useCallback(
    (delayMs: number) => {
      clearPendingIdleCompactionTimer();
      pendingIdleCompactionTimerRef.current = window.setTimeout(
        () => {
        pendingIdleCompactionTimerRef.current = null;
        lastUserScrollKindRef.current = null;
        setScrollIdleVersion((current) => current + 1);
        },
        Math.max(Math.ceil(delayMs), 0),
      );
    },
    [clearPendingIdleCompactionTimer],
  );

  const scheduleDeferredLayoutVersion = useCallback(
    (delayMs: number) => {
      clearPendingDeferredLayoutTimer();
      pendingDeferredLayoutTimerRef.current = window.setTimeout(
        () => {
        pendingDeferredLayoutTimerRef.current = null;
        bumpLayoutVersion();
        },
        Math.max(Math.ceil(delayMs), 0),
      );
    },
    [bumpLayoutVersion, clearPendingDeferredLayoutTimer],
  );
  const scheduleProgrammaticViewportSync = useCallback(
    (node: HTMLElement) => {
      if (pendingProgrammaticViewportSyncRef.current) {
        return;
      }

      pendingProgrammaticViewportSyncRef.current = true;
      queueMicrotask(() => {
        pendingProgrammaticViewportSyncRef.current = false;
        if (scrollContainerRef.current !== node) {
          return;
        }
        syncViewportFromScrollNode(node);
      });
    },
    [scrollContainerRef, syncViewportFromScrollNode],
  );
  const cancelPostActivationBottomRestore = useCallback(() => {
    clearPendingBottomBoundaryRevealFrame();
    shouldKeepBottomAfterLayoutRef.current = false;
    finishPostActivationMeasuring();
  }, [clearPendingBottomBoundaryRevealFrame, finishPostActivationMeasuring]);
  const scheduleBottomBoundaryReveal = useCallback(
    (node: HTMLElement) => {
      clearPendingBottomBoundaryRevealFrame();
      const revealGeneration = bottomBoundaryRevealGenerationRef.current;
      pendingBottomBoundaryRevealNodeRef.current = node;
      node.dataset.virtualizedBottomBoundaryReveal = "true";
      renderedListRef.current?.classList.add("is-measuring-post-activation");
      setIsMeasuringPostActivation(true);
      setIsBottomBoundaryRevealPending(true);
      setBottomBoundaryRevealToken((current) => current + 1);

      const step = (attempts: number) => {
        pendingBottomBoundaryRevealFrameRef.current =
          window.requestAnimationFrame(() => {
          pendingBottomBoundaryRevealFrameRef.current = null;
          if (
            bottomBoundaryRevealGenerationRef.current !== revealGeneration ||
            scrollContainerRef.current !== node
          ) {
            return;
          }

          shouldKeepBottomAfterLayoutRef.current = true;
            const maxScrollTop = Math.max(
              node.scrollHeight - node.clientHeight,
              0,
            );
          writeScrollTopAndSyncViewport(node, maxScrollTop, {
            intent: "bottom",
          });

          if (attempts + 1 < BOTTOM_BOUNDARY_REVEAL_SETTLE_FRAMES) {
            step(attempts + 1);
          }
        });
      };

      step(0);
    },
    [
      clearPendingBottomBoundaryRevealFrame,
      scrollContainerRef,
      writeScrollTopAndSyncViewport,
    ],
  );

  useLayoutEffect(() => {
    const previousIsActive = previousIsActiveRef.current;
    previousIsActiveRef.current = isActive;
    if (!previousIsActive && isActive && messages.length > 0) {
      setIsMeasuringPostActivation(true);
    }
  }, [isActive, messages.length]);
  useEffect(
    () => () => {
      clearPendingBottomBoundaryRevealFrame();
    },
    [clearPendingBottomBoundaryRevealFrame],
  );
  useEffect(() => {
    if (!isBottomBoundaryRevealPending) {
      return undefined;
    }

    const revealGeneration = bottomBoundaryRevealGenerationRef.current;
    const timeoutId = window.setTimeout(() => {
      if (
        bottomBoundaryRevealGenerationRef.current !== revealGeneration
      ) {
        return;
      }
      const node = scrollContainerRef.current;
      if (node) {
        const maxScrollTop = Math.max(node.scrollHeight - node.clientHeight, 0);
        writeScrollTopAndSyncViewport(node, maxScrollTop, {
          intent: "bottom",
        });
      }
      finishPostActivationMeasuring();
    }, BOTTOM_BOUNDARY_REVEAL_DELAY_MS);

    return () => {
      window.clearTimeout(timeoutId);
    };
  }, [
    bottomBoundaryRevealToken,
    finishPostActivationMeasuring,
    isBottomBoundaryRevealPending,
    scrollContainerRef,
    writeScrollTopAndSyncViewport,
  ]);
  const isActivatingWithMessages =
    !previousIsActiveRef.current && isActive && messages.length > 0;

  const activeViewport = isActive ? scrollContainerRef.current : null;
  const viewportHeight =
    activeViewport?.clientHeight && activeViewport.clientHeight > 0
      ? activeViewport.clientHeight
      : viewport.height;
  const viewportWidth =
    activeViewport?.clientWidth && activeViewport.clientWidth > 0
      ? activeViewport.clientWidth
      : viewport.width;

  const estimateMessageHeight = useCallback(
    (message: Message) => {
      const expandedPromptOpen =
        message.type === "text" &&
        message.author === "you" &&
        Boolean(message.expandedText) &&
        isExpandedPromptOpen(message.id);
      return resolveEstimatedConversationMessageHeight(
        estimatedMessageHeightsRef.current,
        message,
        {
          expandedPromptOpen,
          viewportWidth,
        },
      );
    },
    [viewportWidth],
  );

  const pages = useMemo(
    () => buildMessagePages(messages, messageStartIndex),
    [messageStartIndex, messages],
  );
  const pageKeys = useMemo(
    () => new Set(pages.map((page) => page.key)),
    [pages],
  );
  const currentPageIdentity = useMemo(
    () =>
      Object.fromEntries(
        pages.map((page) => [
          page.key,
          {
            hasTrailingGap: page.hasTrailingGap,
            messages: page.messages,
          },
        ]),
      ),
    [pages],
  );
  const currentPageIdentityRef = useCommittedRef<
    Record<string, PageMeasurementIdentity>
  >(currentPageIdentity);
  const messageLocationById = useMemo(() => {
    const locations = new Map<string, MessageLocation>();
    pages.forEach((page) => {
      page.messages.forEach((message, pageLocalIndex) => {
        locations.set(message.id, {
          message,
          messageIndex: page.startIndex + pageLocalIndex,
          pageIndex: page.pageIndex,
          pageLocalIndex,
        });
      });
    });
    return locations;
  }, [pages]);

  const pageHeights = useMemo(
    () =>
      pages.map((page) => {
        const measuredHeight = pageHeightsRef.current[page.key];
        if (
          measuredHeight !== undefined &&
          pageMatchesMeasurement(
            page,
            measuredPageIdentityRef.current[page.key],
          )
        ) {
          // Only value-equal references are adopted during render; even an
          // abandoned render cannot change the cached geometry or content.
          measuredPageIdentityRef.current[page.key] = {
            ...measuredPageIdentityRef.current[page.key],
            hasTrailingGap: page.hasTrailingGap,
            messages: page.messages,
          };
          return measuredHeight;
        }
        const measuredIdentity = measuredPageIdentityRef.current[page.key];
        if (measuredHeight !== undefined && measuredIdentity) {
          const pageIsMounted = Array.from(
            renderedListRef.current?.querySelectorAll<HTMLElement>(
              ".virtualized-message-page[data-page-key]",
            ) ?? [],
          ).some((pageNode) => pageNode.dataset.pageKey === page.key);
          const preservesMountedContent = pagePreservesMountedMeasurement(
            page,
            measuredIdentity,
          );
          if (pageIsMounted && preservesMountedContent) {
            // This mounted band's existing cards survive the commit. Preserve
            // its measured geometry until the page layout effect measures the
            // updated DOM before paint, rather than selecting a provisional
            // viewport from estimates during streaming. Evicted or different
            // message identities still invalidate immediately.
            return measuredHeight;
          }
        }
        delete pageHeightsRef.current[page.key];
        delete measuredPageIdentityRef.current[page.key];

        const cacheKey = buildPageEstimateCacheKey(page, viewportWidth);
        const cachedEstimate = estimatedPageHeightsRef.current[page.key];
        if (
          cachedEstimate?.cacheKey === cacheKey &&
          pageMatchesMeasurement(page, cachedEstimate.identity)
        ) {
          cachedEstimate.identity = {
            hasTrailingGap: page.hasTrailingGap,
            messages: page.messages,
          };
          return cachedEstimate.height;
        }

        const estimatedHeight = estimatePageHeight(page, estimateMessageHeight);
        estimatedPageHeightsRef.current[page.key] = {
          cacheKey,
          height: estimatedHeight,
          identity: {
            hasTrailingGap: page.hasTrailingGap,
            messages: page.messages,
          },
        };
        return estimatedHeight;
      }),
    [estimateMessageHeight, layoutVersion, pages, viewportWidth],
  );
  const layoutPageHeights = useMemo(
    () =>
      Object.fromEntries(
        pages.map((page, pageIndex) => [
          page.key,
          pageHeights[pageIndex] ?? 0,
        ]),
      ),
    [pageHeights, pages],
  );
  const layoutPageHeightsRef = useCommittedRef<Record<string, number>>(
    layoutPageHeights,
  );
  const pageLayout = useMemo(() => withHistoryExtent(buildPageLayout(pageHeights), historyBeforePx, historyAfterPx), [pageHeights, historyBeforePx, historyAfterPx]);
  const estimatedBottomScrollTop = clampVirtualizedViewportScrollTop({
    scrollTop: pageLayout.totalHeight - viewportHeight,
    viewportHeight,
    totalHeight: pageLayout.totalHeight,
  });
  const shouldUseEstimatedBottomViewport =
    preferInitialEstimatedBottomViewport &&
    isActive &&
    isMeasuringPostActivation &&
    pages.length >= POST_ACTIVATION_ESTIMATED_BOTTOM_MIN_PAGES &&
    !hasConversationSearch &&
    !hasUserScrollInteraction &&
    pendingProgrammaticScrollTopRef.current === null &&
    !isDetachedFromBottomRef.current;
  const rawViewportScrollTop = shouldUseEstimatedBottomViewport
    ? estimatedBottomScrollTop
    : activeViewport
      ? activeViewport.scrollTop
      : viewport.scrollTop;
  const viewportScrollTop = clampVirtualizedViewportScrollTop({
    scrollTop: rawViewportScrollTop,
    viewportHeight,
    totalHeight: pageLayout.totalHeight,
  });
  const visiblePageRange = useMemo(() => {
    if (pages.length === 0) {
      return { startIndex: 0, endIndex: 0 };
    }
    return findVirtualizedMessageRange(
      pageLayout.tops,
      pageHeights,
      viewportScrollTop,
      viewportHeight,
      0,
      0,
    );
  }, [
    pageHeights,
    pageLayout.tops,
    pages.length,
    viewportHeight,
    viewportScrollTop,
  ]);
  const visiblePageRangeRef = useCommittedRef(visiblePageRange);

  const activeConversationSearchLocation =
    activeConversationSearchMessageId !== null
      ? messageLocationById.get(activeConversationSearchMessageId)
      : undefined;
  const activeConversationSearchScrollTop = useMemo(() => {
    if (!hasConversationSearch || !activeConversationSearchLocation) {
      return null;
    }

    const page = pages[activeConversationSearchLocation.pageIndex];
    if (!page) {
      return null;
    }

    const messageOffsetWithinPage = estimateMessageOffsetWithinPage(
      page,
      activeConversationSearchLocation.pageLocalIndex,
      estimateMessageHeight,
    );
    if (messageOffsetWithinPage === null) {
      return null;
    }
    const messageTop =
      (pageLayout.tops[activeConversationSearchLocation.pageIndex] ?? 0) +
      messageOffsetWithinPage;
    const messageHeight = estimateMessageHeight(
      activeConversationSearchLocation.message,
    );
    return Math.max(
      messageTop - Math.max((viewportHeight - messageHeight) / 2, 0),
      0,
    );
  }, [
    activeConversationSearchLocation,
    estimateMessageHeight,
    hasConversationSearch,
    pageLayout.tops,
    pages,
    viewportHeight,
  ]);

  const activeMountedBufferAbovePx = shouldUseEstimatedBottomViewport
    ? 0
    : Math.max(
        viewportHeight * ACTIVE_MOUNTED_RESERVE_ABOVE_VIEWPORTS,
        DEFAULT_VIRTUALIZED_VIEWPORT_HEIGHT,
      );
  const activeMountedBufferBelowPx = shouldUseEstimatedBottomViewport
    ? 0
    : Math.max(
        viewportHeight * ACTIVE_MOUNTED_RESERVE_BELOW_VIEWPORTS,
        DEFAULT_VIRTUALIZED_VIEWPORT_HEIGHT,
      );
  const activeMountedExtraPagesBelow = shouldUseEstimatedBottomViewport
    ? 0
    : ACTIVE_MOUNTED_EXTRA_PAGES_BELOW;
  // Active scroll keeps a working set around the viewport instead of waiting
  // until the reader is close to a band edge. The symmetric pixel reserve
  // keeps upward and downward momentum on real DOM; extra whole-page
  // hysteresis below still covers large collapses of expandable cards.
  const workingMountedPageRange = useMemo(() => {
    if (pages.length === 0) {
      return { startIndex: 0, endIndex: 0 };
    }

    const baseRange = findVirtualizedMessageRange(
      pageLayout.tops,
      pageHeights,
      viewportScrollTop,
      viewportHeight,
      activeMountedBufferAbovePx,
      activeMountedBufferBelowPx,
    );

    return {
      startIndex: baseRange.startIndex,
      endIndex: Math.min(
        baseRange.endIndex + activeMountedExtraPagesBelow,
        pages.length,
      ),
    };
  }, [
    activeMountedExtraPagesBelow,
    activeMountedBufferAbovePx,
    activeMountedBufferBelowPx,
    pageHeights,
    pageLayout.tops,
    pages.length,
    viewportHeight,
    viewportScrollTop,
  ]);
  const [mountedPageRange, setMountedPageRange] = useState<VirtualizedRange>(
    workingMountedPageRange,
  );
  const mountedPageRangeRef = useCommittedRef(mountedPageRange);
  const applyMountedPageRange = useCallback(
    (
      nextRange: VirtualizedRange,
      options: { flush?: boolean; preserveCoveringRange?: boolean } = {},
    ) => {
      const currentRange = mountedPageRangeRef.current;
      // During activation, a pane bottom-pin can request a narrower range
      // before the reserve pages have published their real heights. Replacing
      // those mounted pages with estimated spacers briefly lowers the native
      // scroll maximum, even if the covering range returns before paint.
      // Keep this incoming band until measurement hands it over or its
      // activation lease expires; reader-owned navigation and ordinary
      // post-activation compaction remain unchanged.
      const preserveActivationCoverage =
        isMeasuringPostActivationRef.current &&
        performance.now() < activationCoverageUntilRef.current &&
        (!tailFollowIntentIsAuthoritativeRef.current || tailFollowIntentRef.current) &&
        shouldKeepBottomAfterLayoutRef.current &&
        !isDetachedFromBottomRef.current &&
        !hasUserScrollInteractionRef.current;
      if (
        rangesEqual(currentRange, nextRange) ||
        ((options.preserveCoveringRange === true || preserveActivationCoverage) &&
          currentRange.startIndex <= nextRange.startIndex &&
          currentRange.endIndex >= nextRange.endIndex)
      ) {
        return;
      }

      // Live output can request bottom-follow after a message render even when
      // the currently mounted page band already covers the requested bottom
      // range. Avoiding an identical write -- or a temporary narrowing of a
      // wider covering band -- prevents a second conversation render in the
      // same visual update, which otherwise presents as a small jump or flash
      // while command output is streaming.
      mountedPageRangeRef.current = nextRange;
      if (options.flush) {
        flushSync(() => {
          setMountedPageRange(nextRange);
        });
        return;
      }
      setMountedPageRange(nextRange);
    },
    [],
  );
  const captureMountedPrependRestore = useCallback(
    (node: HTMLElement): MountedPrependRestore => ({
      anchor: captureFirstVisibleMountedMessageAnchor(
        renderedListRef.current,
        node,
      ),
      scrollHeight: node.scrollHeight,
      scrollTop: node.scrollTop,
      writeIntent:
        !hasUserScrollInteractionRef.current &&
        isScrollContainerNearBottom(node)
          ? "bottom"
          : "mounted-range",
      userScrollGeneration: userScrollGenerationRef.current,
    }),
    [],
  );
  const advanceUserScrollGeneration = useCallback((
    cause: "navigation" | "position_restore" = "navigation", origin?: object,
  ) => {
    userScrollGenerationRef.current += 1;
    // A restore supersedes stale geometry, but a requested jump can still
    // be waiting for its page while the current reading point is preserved.
    if (cause === "navigation") lastNavigationGenerationRef.current = userScrollGenerationRef.current;
    const reader = latestVisibleMessageAnchorRef.current;
    if (reader?.unreportedScroll) {
      latestVisibleMessageAnchorRef.current = { ...reader, unreportedScroll: undefined };
    }
    const node = scrollContainerRef.current;
    if (node) {
      if (cause === "navigation") notifyMessageStackNavigationStart(node, origin);
      clearMessageStackVirtualizerPositionCorrection(node);
    }
  }, [scrollContainerRef]);
  const beginUserScrollNavigation = useCallback((origin?: object) => {
    advanceUserScrollGeneration("navigation", origin);
    pendingProgrammaticNavigationUntilRef.current =
      performance.now() + MESSAGE_STACK_BOTTOM_FOLLOW_SCROLL_MS;
    return userScrollGenerationRef.current;
  }, [advanceUserScrollGeneration]);
  const getUserScrollGeneration = useCallback(
    (scope?: "navigation") => scope === "navigation"
      ? lastNavigationGenerationRef.current : userScrollGenerationRef.current,
    [],
  );
  const captureLatestVisibleMessageAnchor = useCallback((node: HTMLElement) => {
    const anchor = captureFirstVisibleMountedMessageAnchor(
      renderedListRef.current,
      node,
      peekMessageStackVirtualizerPositionCorrection(node) ?? lastNativeScrollTopRef.current,
    );
    // A spacer-only range is transient. A visible prompt, however, means
    // the reader has left the transcript, even before the pane sees scroll.
    if (!anchor && latestVisibleMessageAnchorRef.current && captureQueuedAnchor(node)) {
      latestVisibleMessageAnchorRef.current = null;
      return null;
    }
    latestVisibleMessageAnchorRef.current = retainLatestVisibleMessageAnchor(
      latestVisibleMessageAnchorRef.current,
      anchor,
    );
    return anchor;
  }, []);
  const pageLayoutTopsRef = useCommittedRef(pageLayout.tops);
  const pageHeightsRefForScroll = useCommittedRef(pageHeights);
  const pagesLengthRef = useCommittedRef(pages.length);
  const activeMountedBufferAbovePxRef = useCommittedRef(
    activeMountedBufferAbovePx,
  );
  const activeMountedBufferBelowPxRef = useCommittedRef(
    activeMountedBufferBelowPx,
  );

  // See the search pin state-machine comment above
  // `releaseConversationSearchPinForUserScroll`.
  const searchPinnedMountedPageRange = useMemo(() => {
    if (
      !isActive ||
      !hasConversationSearch ||
      releasedConversationSearchPositionKey ===
        activeConversationSearchPositionKey ||
      activeConversationSearchScrollTop === null ||
      pages.length === 0
    ) {
      return null;
    }

    const baseRange = findVirtualizedMessageRange(
      pageLayout.tops,
      pageHeights,
      activeConversationSearchScrollTop,
      viewportHeight,
      activeMountedBufferAbovePx,
      activeMountedBufferBelowPx,
    );
    return {
      startIndex: baseRange.startIndex,
      endIndex: Math.min(
        baseRange.endIndex + ACTIVE_MOUNTED_EXTRA_PAGES_BELOW,
        pages.length,
      ),
    };
  }, [
    activeConversationSearchPinKey,
    activeConversationSearchPositionKey,
    activeConversationSearchScrollTop,
    activeMountedBufferAbovePx,
    activeMountedBufferBelowPx,
    hasConversationSearch,
    isActive,
    pageHeights,
    pageLayout.tops,
    pages.length,
    releasedConversationSearchPositionKey,
    viewportHeight,
  ]);
  const preserveMountedPageRangeForPrepend =
    historyPrefixCorrectionPending ||
    isMessagePrependCommit ||
    pendingPrependedMessageAnchorRef.current !== null;
  // Reusing the old page indices can replace a tall message with a short
  // spacer. Mount the reader in the first prepend commit so the browser
  // cannot clamp away a move before the layout effect measures it.
  const prependReader = isMessagePrependCommit && isDetachedFromBottomRef.current &&
    !pendingPrependedTopBoundaryRef.current && !searchPinnedMountedPageRange
    ? pendingDeferredLayoutAnchorRef.current ?? latestVisibleMessageAnchorRef.current
    : null;
  const prependReaderPage = prependReader && !prependReader.predictedFromWheel
    ? messageLocationById.get(prependReader.messageId)?.pageIndex
    : undefined;
  const renderedMountedPageRange = useMemo(() => {
    if (prependReaderPage !== undefined) {
      return mountedRangeForPrependedReader(prependReaderPage, pages.length);
    }
    return resolveRenderedMountedPageRange({
      mountedPageRange,
      pagesLength: pages.length,
      preserveMountedPageRange: preserveMountedPageRangeForPrepend,
      searchPinnedMountedPageRange,
      visiblePageRange,
      workingMountedPageRange,
    });
  }, [
    mountedPageRange,
    pages.length,
    prependReaderPage,
    preserveMountedPageRangeForPrepend,
    searchPinnedMountedPageRange,
    visiblePageRange,
    workingMountedPageRange,
  ]);
  useLayoutEffect(() => {
    if (
      preserveMountedPageRangeForPrepend ||
      searchPinnedMountedPageRange !== null ||
      rangesEqual(mountedPageRange, renderedMountedPageRange)
    ) {
      return;
    }

    applyMountedPageRange(renderedMountedPageRange);
  }, [
    applyMountedPageRange,
    mountedPageRange,
    preserveMountedPageRangeForPrepend,
    renderedMountedPageRange,
    searchPinnedMountedPageRange,
  ]);

  const mountedPages = useMemo(
    () =>
      pages.slice(
        renderedMountedPageRange.startIndex,
        renderedMountedPageRange.endIndex,
      ),
    [
      pages,
      renderedMountedPageRange.endIndex,
      renderedMountedPageRange.startIndex,
    ],
  );
  const topSpacerHeight =
    pageLayout.tops[renderedMountedPageRange.startIndex] ?? historyBeforePx;
  const mountedPageEndOffset =
    renderedMountedPageRange.endIndex <= renderedMountedPageRange.startIndex
      ? topSpacerHeight
      : (pageLayout.tops[renderedMountedPageRange.endIndex - 1] ??
          topSpacerHeight) +
        (pageHeights[renderedMountedPageRange.endIndex - 1] ?? 0);
  const bottomSpacerHeight = Math.max(
    pageLayout.totalHeight - mountedPageEndOffset,
    0,
  );
  const preferImmediateHeavyRender =
    !isMeasuringPostActivation &&
    !isActivatingWithMessages &&
    !hasUserScrollInteraction;
  // Always allow deferred-heavy activation in the React context. The actual
  // suspension during fast scroll is driven by the DOM-attribute mechanism
  // (`data-deferred-render-suspended` + DEFERRED_RENDER_RESUME_EVENT) inside
  // `DeferredHeavyContent`, which resumes after
  // DEFERRED_HEAVY_ACTIVATION_COOLDOWN_MS (10ms). Gating here on a ref-derived
  // boolean would not actually re-render at the 10ms mark — the next re-render
  // is typically the 200ms idle compaction pass, which is far too late for
  // heavy markdown to come back after the user stops scrolling.
  const allowDeferredHeavyActivation = true;

  const buildWorkingMountedRangeForScrollTop = useCallback(
    (scrollTop: number, clientHeight: number) => {
      const baseRange = findVirtualizedMessageRange(
        pageLayoutTopsRef.current,
        pageHeightsRefForScroll.current,
        scrollTop,
        clientHeight > 0 ? clientHeight : DEFAULT_VIRTUALIZED_VIEWPORT_HEIGHT,
        activeMountedBufferAbovePxRef.current,
        activeMountedBufferBelowPxRef.current,
      );
      return {
        startIndex: baseRange.startIndex,
        endIndex: Math.min(
          baseRange.endIndex + ACTIVE_MOUNTED_EXTRA_PAGES_BELOW,
          pagesLengthRef.current,
        ),
      };
    },
    [],
  );
  const buildBottomMountedRange = useCallback((clientHeight: number) => {
      const pageCount = pagesLengthRef.current;
      if (pageCount === 0) {
        return { startIndex: 0, endIndex: 0 };
      }

      const viewportHeight =
        clientHeight > 0 ? clientHeight : DEFAULT_VIRTUALIZED_VIEWPORT_HEIGHT;
      const lastPageIndex = pageCount - 1;
      const totalHeight =
        (pageLayoutTopsRef.current[lastPageIndex] ?? 0) +
        (pageHeightsRefForScroll.current[lastPageIndex] ?? 0);
      return findVirtualizedMessageRange(
        pageLayoutTopsRef.current,
        pageHeightsRefForScroll.current,
        Math.max(totalHeight - viewportHeight, 0),
        viewportHeight,
        viewportHeight * BOUNDARY_SEEK_MOUNTED_RESERVE_ABOVE_VIEWPORTS,
        viewportHeight * BOUNDARY_SEEK_MOUNTED_RESERVE_BELOW_VIEWPORTS,
      );
  }, []);
  const mountBottomBoundary = useCallback(
    (node: HTMLElement) => {
      if (
        scrollContainerRef.current !== node ||
        !pendingBottomBoundarySeekRef.current
      ) {
        return;
      }

      applyMountedPageRange(buildBottomMountedRange(node.clientHeight));
      setBottomBoundarySeekVersion((version) => version + 1);
    },
    [applyMountedPageRange, buildBottomMountedRange, scrollContainerRef],
  );
  const expandRangeToRenderedPageEdges = useCallback(
    (
      node: HTMLElement,
      nextRange: VirtualizedRange,
      scrollDelta: number,
    ): VirtualizedRange => {
      const pageNodes = renderedListRef.current
        ? Array.from(
            renderedListRef.current.querySelectorAll<HTMLElement>(
              ".virtualized-message-page[data-page-key]",
            ),
          )
        : [];
      if (pageNodes.length === 0) {
        return nextRange;
      }

      const renderedCoverageHeight =
        resolveRenderedPageCoverageHeight(pageNodes);
      const containerRect = node.getBoundingClientRect();
      let nextStartIndex = nextRange.startIndex;
      let nextEndIndex = nextRange.endIndex;

      if (scrollDelta < 0) {
        const firstPageRect = pageNodes[0]!.getBoundingClientRect();
        const renderedMountedTop =
          node.scrollTop + (firstPageRect.top - containerRect.top);
        const desiredMountedTop = Math.max(
          node.scrollTop - activeMountedBufferAbovePxRef.current,
          0,
        );
        let missingAbovePx = renderedMountedTop - desiredMountedTop;
        while (missingAbovePx > 0 && nextStartIndex > 0) {
          nextStartIndex -= 1;
          missingAbovePx -= resolvePageCoverageHeight(
            pageHeightsRefForScroll.current,
            nextStartIndex,
            renderedCoverageHeight,
          );
        }
      } else if (scrollDelta > 0) {
        const lastPageRect =
          pageNodes[pageNodes.length - 1]!.getBoundingClientRect();
        const renderedMountedBottom =
          node.scrollTop + (lastPageRect.bottom - containerRect.top);
        const desiredMountedBottom =
          node.scrollTop +
          node.clientHeight +
          activeMountedBufferBelowPxRef.current;
        let missingBelowPx = desiredMountedBottom - renderedMountedBottom;
        while (missingBelowPx > 0 && nextEndIndex < pagesLengthRef.current) {
          missingBelowPx -= resolvePageCoverageHeight(
            pageHeightsRefForScroll.current,
            nextEndIndex,
            renderedCoverageHeight,
          );
          nextEndIndex += 1;
        }
      }

      return {
        startIndex: nextStartIndex,
        endIndex: nextEndIndex,
      };
    },
    [],
  );

  const reconcileMountedRangeForNativeScroll = useCallback(
    (
      node: HTMLElement,
      scrollDelta: number,
      scrollKind: UserScrollKind,
      options: { allowSeekFlush?: boolean; flush?: boolean } = {},
    ) => {
      const nextWorkingRange = buildWorkingMountedRangeForScrollTop(
        node.scrollTop,
        node.clientHeight,
      );

      const currentRange = mountedPageRangeRef.current;
      const resolvedScrollKind =
        scrollKind === "incremental" &&
        shouldCollapseIncrementalMountedRange(currentRange, nextWorkingRange)
          ? "seek"
          : scrollKind;
      let nextRange: VirtualizedRange = currentRange;

      if (resolvedScrollKind === "seek") {
        nextRange = nextWorkingRange;
      } else if (resolvedScrollKind === "page_jump") {
        nextRange = expandRangeToRenderedPageEdges(
          node,
          {
            startIndex: Math.min(
              currentRange.startIndex,
              nextWorkingRange.startIndex,
            ),
            endIndex: Math.max(
              currentRange.endIndex,
              nextWorkingRange.endIndex,
            ),
          },
          scrollDelta,
        );
      } else if (scrollDelta !== 0) {
        nextRange = expandRangeToRenderedPageEdges(
          node,
          {
            startIndex: Math.min(
              currentRange.startIndex,
              nextWorkingRange.startIndex,
            ),
            endIndex: Math.max(
              currentRange.endIndex,
              nextWorkingRange.endIndex,
            ),
          },
          scrollDelta,
        );
      } else {
        nextRange = {
          startIndex: Math.min(
            currentRange.startIndex,
            nextWorkingRange.startIndex,
          ),
          endIndex: Math.max(currentRange.endIndex, nextWorkingRange.endIndex),
        };
      }

      if (rangesEqual(nextRange, currentRange)) {
        return;
      }

      if (resolvedScrollKind === "seek" || resolvedScrollKind === "page_jump") {
        lastUserScrollKindRef.current = resolvedScrollKind;
        pendingAggressiveIdleCompactionRef.current = true;
      }

      // Pages mounted above the viewport replace their estimated spacer with
      // real heights; anchor the visible message across that commit. A reader
      // who scrolled away from the tail is anchored even near the bottom,
      // where an unanchored shrink would also clamp scrollTop.
      if (
        (resolvedScrollKind === "incremental" ||
          resolvedScrollKind === "page_jump") &&
        nextRange.startIndex < currentRange.startIndex &&
        (!isScrollContainerNearBottom(node) || isDetachedFromBottomRef.current)
      ) {
        if (skipNextMountedPrependRestoreRef.current) {
          skipNextMountedPrependRestoreRef.current = false;
        } else {
          pendingMountedPrependRestoreRef.current =
            captureMountedPrependRestore(node);
        }
      } else if (
        resolvedScrollKind === "seek" ||
        resolvedScrollKind === "page_jump"
      ) {
        pendingMountedPrependRestoreRef.current = null;
        skipNextMountedPrependRestoreRef.current = false;
      }

      applyMountedPageRange(nextRange, {
        flush:
          options.flush ||
          (options.allowSeekFlush !== false &&
            (resolvedScrollKind === "seek" ||
              resolvedScrollKind === "page_jump")),
      });
    },
    [
      applyMountedPageRange,
      buildWorkingMountedRangeForScrollTop,
      captureMountedPrependRestore,
      expandRangeToRenderedPageEdges,
    ],
  );
  const prewarmMountedRangeForUpwardWheel = useCallback(
    (node: HTMLElement, wheelDeltaY: number) => {
      if (wheelDeltaY >= 0) {
        return;
      }

      const projectedScrollTop = Math.max(node.scrollTop + wheelDeltaY, 0);
      if (Math.abs(projectedScrollTop - node.scrollTop) < 1) {
        return;
      }

      const currentRange = mountedPageRangeRef.current;
      const projectedWorkingRange = buildWorkingMountedRangeForScrollTop(
        projectedScrollTop,
        node.clientHeight,
      );
      const nextRange = expandRangeToRenderedPageEdges(
        node,
        {
          startIndex: Math.min(
            currentRange.startIndex,
            projectedWorkingRange.startIndex,
          ),
          endIndex: Math.max(
            currentRange.endIndex,
            projectedWorkingRange.endIndex,
          ),
        },
        wheelDeltaY,
      );
      if (rangesEqual(nextRange, currentRange)) {
        return;
      }

      if (
        nextRange.startIndex < currentRange.startIndex &&
        (!isScrollContainerNearBottom(node) || isDetachedFromBottomRef.current)
      ) {
        if (skipNextMountedPrependRestoreRef.current) {
          skipNextMountedPrependRestoreRef.current = false;
        } else {
          pendingMountedPrependRestoreRef.current =
            captureMountedPrependRestore(node);
        }
      }
      applyMountedPageRange(nextRange, { flush: true });
    },
    [
      applyMountedPageRange,
      buildWorkingMountedRangeForScrollTop,
      captureMountedPrependRestore,
      expandRangeToRenderedPageEdges,
    ],
  );

  const prependRestoreVersion = useRef(0);
  const flushPrependLayout = useCallback(() => {
    // A prepend can mount rows above the anchor both before and during
    // restoration. Use their measured heights before they become spacers.
    if (pendingDeferredLayoutTimerRef.current !== null) {
      clearPendingDeferredLayoutTimer();
      bumpLayoutVersion();
    }
  }, [bumpLayoutVersion, clearPendingDeferredLayoutTimer]);

  const hasQueuedReader = useStableEvent(() => virtualizerHandleRef?.hasQueuedReader?.(sessionId) ?? false);
  const { readBeforePrepend, prependSnapshotRef } = useVirtualizedConversationPrependEffects({
    advanceUserScrollGeneration,
    hasQueuedReader,
    getPendingRestoreMessageId: virtualizerHandleRef?.getPendingRestoreMessageId,
    historyPrefixCorrectionPending,
    prependRestoreVersion,
    tailFollowIntent: tailFollowIntentIsAuthoritative && tailFollowIntent,
    applyMountedPageRange,
    buildWorkingMountedRangeForScrollTop,
    flushPrependLayout,
    estimateMessageHeight,
    getUserScrollGeneration,
    hasUserScrollInteractionRef,
    isActive,
    isDetachedFromBottomRef,
    lastNativeScrollTopRef,
    latestVisibleMessageAnchorRef,
    layoutVersion,
    messageLocationById,
    messages,
    mountedPageRange,
    mountedPageRangeRef,
    pageLayout,
    pages,
    pendingDeferredLayoutAnchorRef,
    pendingMountedPrependRestoreRef,
    pendingPrependedBottomGapRef,
    pendingPrependedMessageAnchorRef,
    pendingPrependedTopBoundaryRef,
    previousMessageWindowRef,
    renderedListRef,
    scrollContainerRef,
    sessionId,
    shouldKeepBottomAfterLayoutRef,
    skipNextMountedPrependRestoreRef,
    viewportHeight,
    writeScrollTopAndSyncViewport,
  });

  const retryClampedAnchor = useStableEvent(() => {
    const node = scrollContainerRef.current;
    const pending = pendingDeferredLayoutAnchorRef.current;
    const reader = pending ?? latestVisibleMessageAnchorRef.current;
    if (!node || !isActive || !isDetachedFromBottomRef.current || !reader ||
        reader.unreportedScroll || pending?.isCurrent?.() === false || hasQueuedReader()) return;

    // The page may shrink and grow again before the native scroll event.
    // Remember the browser's clamp without changing the reading depth.
    const previousTop = peekMessageStackVirtualizerPositionCorrection(node) ?? lastNativeScrollTopRef.current;
    if (movedFromReaderPosition(node, previousTop)) return;
    if (node.scrollTop < previousTop) {
      const clamp = classifyMountedMessageAnchorClamp(renderedListRef.current, node, reader, previousTop);
      if (clamp?.kind !== "clamped") return;
      pendingDeferredLayoutAnchorRef.current = retainMeasuredReaderAnchor(pending, reader, clamp.slotTop);
      lastNativeScrollTopRef.current = node.scrollTop;
      pendingProgrammaticScrollTopRef.current = null;
      recordMessageStackPassiveClamp(node);
      notifyMessageStackReaderLanding(node, reader, "limited");
      return;
    }
    restoreDeferredAnchor("page-resize");
  });
  useVirtualizedConversationHandle({
    retryClampedAnchor,
    prependRestoreVersion,
    estimatedResidentHeightPx: pageLayout.totalHeight - historyBeforePx - historyAfterPx,
    beginUserScrollNavigation,
    applyMountedPageRange,
    buildWorkingMountedRangeForScrollTop,
    clearPendingDeferredLayoutTimer,
    clearPendingIdleCompactionTimer,
    estimateMessageHeight,
    getUserScrollGeneration,
    isActive,
    isDetachedFromBottomRef,
    lastNativeScrollTopRef,
    lastUserScrollInputTimeRef,
    lastUserScrollKindRef,
    latestVisibleMessageAnchorRef,
    messageLocationById,
    messages,
    mountedPageRangeRef,
    pageHeightsRef,
    pageLayout,
    pages,
    pendingAggressiveIdleCompactionRef,
    pendingDeferredLayoutAnchorRef,
    pendingMountedPrependRestoreRef,
    pendingPrependedMessageAnchorRef,
    pendingProgrammaticBottomFollowUntilRef,
    pendingProgrammaticScrollTopRef,
    renderedListRef,
    renderedMountedPageRange,
    scrollContainerRef,
    sessionId,
    setHasUserScrollInteraction,
    shouldKeepBottomAfterLayoutRef,
    skipNextMountedPrependRestoreRef,
    viewportHeight,
    viewportScrollTop,
    viewportWidth,
    virtualizerHandleRef,
    visiblePageRange,
    writeScrollTopAndSyncViewport,
  });

  useEffect(() => {
    return () => {
      clearPendingDeferredLayoutTimer();
      clearPendingDeferredRenderResumeTimer();
      clearPendingIdleCompactionTimer();
      pendingDeferredRenderSuspendedNodeRef.current?.removeAttribute(
        DEFERRED_RENDER_SUSPENDED_ATTRIBUTE,
      );
      pendingDeferredRenderSuspendedNodeRef.current = null;
      pendingProgrammaticViewportSyncRef.current = false;
    };
  }, [
    clearPendingDeferredLayoutTimer,
    clearPendingDeferredRenderResumeTimer,
    clearPendingIdleCompactionTimer,
  ]);

  useEffect(() => {
    pageHeightsRef.current = Object.fromEntries(
      Object.entries(pageHeightsRef.current).filter(([pageKey]) =>
        pageKeys.has(pageKey),
      ),
    );
    measuredPageIdentityRef.current = Object.fromEntries(
      Object.entries(measuredPageIdentityRef.current).filter(([pageKey]) =>
        pageKeys.has(pageKey),
      ),
    );
    estimatedPageHeightsRef.current = Object.fromEntries(
      Object.entries(estimatedPageHeightsRef.current).filter(([pageKey]) =>
        pageKeys.has(pageKey),
      ),
    );
  }, [pageKeys]);

  useVirtualizedConversationMountedRangeEffects({
    applyMountedPageRange,
    captureMountedPrependRestore,
    hasUserScrollInteractionRef,
    isActive,
    lastUserScrollInputTimeRef,
    lastUserScrollKindRef,
    layoutVersion,
    mountedPageRange,
    pageHeights,
    pagesLength: pages.length,
    pendingAggressiveIdleCompactionRef,
    pendingIdleCompactionTimerRef,
    pendingMountedPrependRestoreRef,
    preserveMountedPageRangeForPrepend,
    pendingProgrammaticBottomFollowUntilRef,
    renderedListRef,
    scrollContainerRef,
    scrollIdleVersion,
    searchPinnedMountedPageRange,
    userScrollAdjustmentCooldownMs:
      VIRTUALIZED_USER_SCROLL_ADJUSTMENT_COOLDOWN_MS,
    viewportScrollTop,
    visiblePageRange,
    workingMountedPageRange,
  });

  useLayoutEffect(() => {
    if (
      !isActive ||
      !hasConversationSearch ||
      !activeConversationSearchPositionKey ||
      !activeConversationSearchMessageId ||
      activeConversationSearchScrollTop === null
    ) {
      lastPinnedConversationSearchPositionKeyRef.current = null;
      return;
    }

    // The mount-band pin above uses the full search key so query changes can
    // re-arm mounted pages. This scroll-position guard only keys by session
    // and message so refining the query does not keep re-centering the same
    // active match while the user types.
    if (
      lastPinnedConversationSearchPositionKeyRef.current ===
      activeConversationSearchPositionKey
    ) {
      return;
    }

    const node = scrollContainerRef.current;
    if (!node) {
      return;
    }

    const mountedTargetSlot = findMountedMessageSlotById(
      renderedListRef.current,
      activeConversationSearchMessageId,
    );
    if (!mountedTargetSlot) {
      const nextMountedRange = buildWorkingMountedRangeForScrollTop(
        activeConversationSearchScrollTop,
        node.clientHeight,
      );
      if (!rangesEqual(mountedPageRangeRef.current, nextMountedRange)) {
        pendingMountedPrependRestoreRef.current = null;
        applyMountedPageRange(nextMountedRange);
      }
      if (Math.abs(node.scrollTop - activeConversationSearchScrollTop) >= 1) {
        shouldKeepBottomAfterLayoutRef.current = false;
      }
      writeScrollTopAndSyncViewport(node, activeConversationSearchScrollTop);
      return;
    }

    const nodeRect = node.getBoundingClientRect();
    const targetRect = mountedTargetSlot.getBoundingClientRect();
    const hasMountedTargetGeometry =
      targetRect.height > 0 || Math.abs(targetRect.top - nodeRect.top) >= 1;
    const nextScrollTop = hasMountedTargetGeometry
      ? Math.max(
          node.scrollTop +
            (targetRect.top - nodeRect.top) -
            Math.max((viewportHeight - targetRect.height) / 2, 0),
          0,
        )
      : activeConversationSearchScrollTop;

    const nextMountedRange = buildWorkingMountedRangeForScrollTop(
      nextScrollTop,
      node.clientHeight,
    );
    if (!rangesEqual(mountedPageRangeRef.current, nextMountedRange)) {
      pendingMountedPrependRestoreRef.current = null;
      applyMountedPageRange(nextMountedRange);
    }
    if (Math.abs(node.scrollTop - nextScrollTop) >= 1) {
      shouldKeepBottomAfterLayoutRef.current = false;
    }
    writeScrollTopAndSyncViewport(node, nextScrollTop);
    lastPinnedConversationSearchPositionKeyRef.current =
      activeConversationSearchPositionKey;
  }, [
    activeConversationSearchMessageId,
    activeConversationSearchPositionKey,
    activeConversationSearchScrollTop,
    applyMountedPageRange,
    buildWorkingMountedRangeForScrollTop,
    hasConversationSearch,
    isActive,
    scrollContainerRef,
    viewportHeight,
    writeScrollTopAndSyncViewport,
  ]);

  useLayoutEffect(() => {
    const pendingRestore = pendingMountedPrependRestoreRef.current;
    if (!pendingRestore) {
      return;
    }
    pendingMountedPrependRestoreRef.current = null;

    const node = scrollContainerRef.current;
    if (!isActive || !node) {
      return;
    }
    if (
      !mountedPrependRestoreIsCurrent(
        pendingRestore,
        userScrollGenerationRef.current,
      )
    ) {
      // The reader moved after this delayed restore was captured. Their live
      // DOM position wins; a second inferred correction would reintroduce the
      // stale writer this guard is removing.
      lastNativeScrollTopRef.current = node.scrollTop;
      syncViewportFromScrollNode(node);
      return;
    }

    const anchorSlot = pendingRestore.anchor
      ? findMountedMessageSlotById(
          renderedListRef.current,
          pendingRestore.anchor.messageId,
        )
      : null;
    const targetScrollTop = anchorSlot && pendingRestore.anchor
      ? measureMountedAnchorTarget(node, anchorSlot, pendingRestore.anchor).requestedTop
      : pendingRestore.scrollTop +
        (node.scrollHeight - pendingRestore.scrollHeight);
    writeScrollTopAndSyncViewport(node, targetScrollTop, {
      intent: pendingRestore.writeIntent,
      preservedAnchor: anchorSlot ? pendingRestore.anchor : null,
    });
    // A fractional adjustment can be skipped or snapped by the browser.
    // Only the actual position is a baseline for later reader movement.
    const committedScrollTop = node.scrollTop;
    const scrollHeightDelta = node.scrollHeight - pendingRestore.scrollHeight;
    const scrollTopDelta = committedScrollTop - pendingRestore.scrollTop;
    pendingPrependNativeReflowRef.current =
      Math.abs(scrollHeightDelta) >= 1 || Math.abs(scrollTopDelta) >= 0.5
        ? {
            expectedScrollHeight: node.scrollHeight,
            expectedScrollTop: committedScrollTop,
            userScrollGeneration: userScrollGenerationRef.current,
          }
        : null;
    lastNativeScrollTopRef.current = committedScrollTop;
  }, [
    isActive,
    mountedPageRange,
    scrollContainerRef,
    syncViewportFromScrollNode,
    writeScrollTopAndSyncViewport,
  ]);

  function restoreDeferredAnchor(source: "layout" | "page-resize") {
    const pendingAnchor = pendingDeferredLayoutAnchorRef.current;
    if (!pendingAnchor) {
      return;
    }
    const node = scrollContainerRef.current;
    if (!isActive || pendingAnchor.isCurrent?.() === false) {
      pendingDeferredLayoutAnchorRef.current = null;
      return;
    }
    if (!node) {
      return;
    }

    // A card can reload after the pane's scoped request has finished.
    // Its local retry must also yield to a jump before scroll delivery.
    if (!pendingAnchor.isCurrent && movedFromReaderPosition(
      node, peekMessageStackVirtualizerPositionCorrection(node) ?? lastNativeScrollTopRef.current,
    )) {
      pendingDeferredLayoutAnchorRef.current = null;
      captureLatestVisibleMessageAnchor(node);
      return;
    }
    const anchorSlot = findMountedMessageSlotById(
      renderedListRef.current,
      pendingAnchor.messageId,
    );
    if (!anchorSlot) {
      return;
    }
    if (messageAnchorPointWasRemoved(anchorSlot, pendingAnchor)) {
      pendingDeferredLayoutAnchorRef.current = null;
      captureLatestVisibleMessageAnchor(node);
      // The shorter card can settle without scrolling. Release the pane's
      // saved depth now, before later growth makes it reachable again.
      notifyMessageStackReaderLanding(node, pendingAnchor, "removed");
      return;
    }

    let landing = measureMountedAnchorRestore(node, anchorSlot, pendingAnchor);
    if (source === "page-resize" && landing.targetTop <= node.scrollTop + ANCHOR_TOLERANCE_PX) {
      return;
    }
    // This slot already includes the committed history prefix. Even a
    // provisional landing supersedes the parent's estimate for this commit.
    prependRestoreVersion.current += 1;
    if (Math.abs(node.scrollTop - landing.targetTop) > ANCHOR_TOLERANCE_PX) {
      writeScrollTopAndSyncViewport(node, landing.targetTop, { intent: "anchor" });
      landing = measureMountedAnchorRestore(node, anchorSlot, pendingAnchor);
    }
    // Estimated geometry and a clamped scrollTop are not a restored reader
    // position. Keep the identity through missing slots or insufficient extent.
    const { remaining, restored } = landing;
    pendingAnchor.measuredSlotTop = landing.slotTop;
    if (restored) {
      pendingDeferredLayoutAnchorRef.current = null;
      lastNativeScrollTopRef.current = node.scrollTop;
      if (pendingAnchor.onRestored) {
        pendingAnchor.onRestored();
      } else {
        // A local reload can finish on image load before any new resize.
        notifyMessageStackReaderLanding(node, pendingAnchor, "corrected");
      }
    } else if (landing.limitedByCard || Math.abs(remaining) <= ANCHOR_TOLERANCE_PX || (
      remaining > 0 && atReaderScrollLimit(node)
    )) {
      // A resize can clamp a write before its native scroll arrives.
      // Re-marking an unchanged landing would cancel a released thumb's
      // final movement as if the retry had issued a new write.
      const landedTop = node.scrollTop;
      const pendingTop = peekMessageStackVirtualizerPositionCorrection(node);
      if (pendingTop !== undefined && pendingTop !== landedTop) {
        markMessageStackVirtualizerPositionCorrection(node, landedTop);
      }
      if (pendingProgrammaticScrollTopRef.current !== null) {
        pendingProgrammaticScrollTopRef.current = landedTop;
      }
      lastNativeScrollTopRef.current = landedTop;
      // Even an exact landing is provisional while content above it loads.
      notifyMessageStackReaderLanding(node, pendingAnchor, "limited");
    }
  }

  useLayoutEffect(() => restoreDeferredAnchor("layout"), [
    captureLatestVisibleMessageAnchor,
    isActive,
    layoutVersion,
    messages,
    pageLayout,
    mountedPageRange,
    scrollContainerRef,
    viewportHeight,
    writeScrollTopAndSyncViewport,
  ]);

  useLayoutEffect(() => {
    if (isMeasuringPostActivation && !isDetachedFromBottomRef.current) {
      shouldKeepBottomAfterLayoutRef.current = true;
    }
  }, [isMeasuringPostActivation]);

  useLayoutEffect(() => {
    if (!isMeasuringPostActivation) {
      return;
    }
    if (!isActive) {
      setIsMeasuringPostActivation(false);
      return;
    }

    const visiblePages = pages.slice(
      visiblePageRange.startIndex,
      visiblePageRange.endIndex,
    );
    if (visiblePages.length === 0) {
      setIsMeasuringPostActivation(false);
      return;
    }

    const allMeasured = visiblePages.every(
      (page) => pageHeightsRef.current[page.key] !== undefined,
    );
    if (!allMeasured) {
      return;
    }

    if (hasUserScrollInteractionRef.current) {
      shouldKeepBottomAfterLayoutRef.current = false;
      setIsMeasuringPostActivation(false);
      return;
    }

    if (isDetachedFromBottomRef.current) {
      setIsMeasuringPostActivation(false);
      return;
    }

    const node = scrollContainerRef.current;
    if (node) {
      const target = Math.max(node.scrollHeight - node.clientHeight, 0);
      writeScrollTopAndSyncViewport(node, target, { intent: "bottom" });
    }
    if (pendingBottomBoundaryRevealFrameRef.current !== null) {
      return;
    }
    setIsMeasuringPostActivation(false);
  }, [
    isActive,
    isMeasuringPostActivation,
    pages,
    scrollContainerRef,
    visiblePageRange.endIndex,
    visiblePageRange.startIndex,
    writeScrollTopAndSyncViewport,
  ]);

  useEffect(() => {
    if (!isMeasuringPostActivation) {
      return;
    }

    const timeoutId = window.setTimeout(() => {
      if (hasUserScrollInteractionRef.current) {
        shouldKeepBottomAfterLayoutRef.current = false;
        setIsMeasuringPostActivation(false);
        return;
      }
      if (isDetachedFromBottomRef.current) {
        setIsMeasuringPostActivation(false);
        return;
    }
    const node = scrollContainerRef.current;
    if (node) {
      const target = Math.max(node.scrollHeight - node.clientHeight, 0);
      writeScrollTopAndSyncViewport(node, target, { intent: "bottom" });
    }
    if (pendingBottomBoundaryRevealFrameRef.current !== null) {
      return;
    }
    shouldKeepBottomAfterLayoutRef.current = true;
    setIsMeasuringPostActivation(false);
    }, 150);

    return () => {
      window.clearTimeout(timeoutId);
    };
  }, [
    isMeasuringPostActivation,
    scrollContainerRef,
    writeScrollTopAndSyncViewport,
  ]);

  useLayoutEffect(() => {
    if (
      !isActive ||
      !shouldKeepBottomAfterLayoutRef.current ||
      isDetachedFromBottomRef.current
    ) {
      clearPendingDeferredBottomRestore();
      return;
    }
    // A programmatic `bottom_follow` smooth-scroll is in flight; the browser is
    // animating toward the previous bottom. Hard-writing scrollTop here would
    // cancel that animation mid-flight (visible jank — scrollbar snaps instead
    // of glides). The cooldown ends naturally when the animation lands or when
    // a real user gesture fires `markUserScroll`.
    if (pendingProgrammaticBottomFollowUntilRef.current >= performance.now()) {
      // The in-flight pane-owned follow supersedes an older page-measurement
      // restore. Clear its explicit authority so an ordinary later layout pass
      // cannot re-arm a stale snap after the animation finishes.
      clearPendingDeferredBottomRestore();
      return;
    }

    const timeSinceUserScroll =
      performance.now() - lastUserScrollInputTimeRef.current;
    if (timeSinceUserScroll < VIRTUALIZED_USER_SCROLL_ADJUSTMENT_COOLDOWN_MS) {
      // Only a page measurement that actually deferred bottom restoration may
      // keep this retry alive. Ordinary layout passes during a near-bottom
      // scrollbar or touch adjustment must never manufacture future authority
      // to snap the reader back down.
      if (isPendingDeferredBottomRestore()) {
        scheduleDeferredBottomRestoreLayoutVersion(
          VIRTUALIZED_USER_SCROLL_ADJUSTMENT_COOLDOWN_MS - timeSinceUserScroll,
        );
      }
      return;
    }

    const node = scrollContainerRef.current;
    if (!node) {
      return;
    }
    if (
      hasUserScrollInteractionRef.current &&
      !isScrollContainerNearBottom(node)
    ) {
      shouldKeepBottomAfterLayoutRef.current = false;
      clearPendingDeferredBottomRestore();
      return;
    }

    clearPendingDeferredBottomRestore();

    // Bottom-follow motion belongs to the pane scroll authority. Writing the
    // new virtualized bottom here runs in a child layout effect before the
    // pane can start its settled follow, so a newly appended prompt moves the
    // visible transcript by its full height in one frame.
    if (!requestMessageStackBottomRepin(node)) {
      const target = Math.max(node.scrollHeight - node.clientHeight, 0);
      writeScrollTopAndSyncViewport(node, target, { intent: "bottom" });
    }
  }, [
    isActive,
    layoutVersion,
    pageLayout.totalHeight,
    clearPendingDeferredBottomRestore,
    isPendingDeferredBottomRestore,
    scheduleDeferredBottomRestoreLayoutVersion,
    scrollContainerRef,
    writeScrollTopAndSyncViewport,
  ]);

  useLayoutEffect(() => {
    if (!isActive || !pendingBottomBoundarySeekRef.current) {
      return;
    }

    const node = scrollContainerRef.current;
    if (!node) {
      return;
    }

    pendingBottomBoundarySeekRef.current = false;
    shouldKeepBottomAfterLayoutRef.current = true;
    isDetachedFromBottomRef.current = false;
    const target = Math.max(node.scrollHeight - node.clientHeight, 0);
    writeScrollTopAndSyncViewport(node, target, { intent: "bottom" });
  }, [
    bottomBoundarySeekVersion,
    isActive,
    mountedPageRange.endIndex,
    mountedPageRange.startIndex,
    scrollContainerRef,
    writeScrollTopAndSyncViewport,
  ]);

  useVirtualizedConversationScrollEvents({
    applyMountedPageRange,
    advanceUserScrollGeneration,
    buildBottomMountedRange,
    cancelPostActivationBottomRestore,
    captureLatestVisibleMessageAnchor,
    clearPendingDeferredBottomRestore,
    clearPendingDeferredLayoutTimer,
    clearPendingIdleCompactionTimer,
    getUserScrollGeneration,
    hasUserScrollInteractionRef,
    isActive,
    isDetachedFromBottomRef,
    isMeasuringPostActivation,
    lastNativeScrollTopRef,
    lastNativeScrollHeightRef,
    lastNativeClientHeightRef,
    lastUserScrollInputTimeRef,
    lastUserScrollKindRef,
    latestVisibleMessageAnchorRef,
    mountBottomBoundary,
    pendingAggressiveIdleCompactionRef,
    pendingBottomBoundaryRevealNodeRef,
    pendingBottomBoundarySeekRef,
    pendingDeferredLayoutAnchorRef,
    pendingMountedPrependRestoreRef,
    pendingPrependNativeReflowRef,
    pendingPrependedBottomGapRef,
    pendingPrependedTopBoundaryRef,
    pendingProgrammaticBottomFollowUntilRef,
    pendingProgrammaticNavigationUntilRef,
    pendingProgrammaticScrollTopRef,
    prewarmMountedRangeForUpwardWheel,
    reconcileMountedRangeForNativeScroll,
    releaseConversationSearchPinForUserScroll,
    renderedListRef,
    scheduleBottomBoundaryReveal,
    scheduleIdleMountedRangeCompaction,
    scheduleProgrammaticViewportSync,
    scrollContainerRef,
    setHasUserScrollInteraction,
    shouldKeepBottomAfterLayoutRef,
    skipNextMountedPrependRestoreRef,
    suspendDeferredRenderActivation,
    syncViewportFromScrollNode,
    tailFollowIntent,
    userScrollAdjustmentCooldownMs:
      VIRTUALIZED_USER_SCROLL_ADJUSTMENT_COOLDOWN_MS,
  });

  useLayoutEffect(() => {
    // The handle and its position-restore listener are both ready now.
    if (isActive && isDetachedFromBottomRef.current) {
      virtualizerHandleRef?.onListMount?.(sessionId);
    }
  }, [isActive, sessionId, virtualizerHandleRef]);

  useLayoutEffect(() => {
    if (!isActive) {
      return undefined;
    }

    const node = scrollContainerRef.current;
    if (!node) {
      return undefined;
    }

    syncViewportFromScrollNode(node);

    let frameId = 0;
    let remainingFrames = ACTIVE_VIEWPORT_STARTUP_RESYNC_FRAMES;
    const tick = () => {
      frameId = 0;
      const currentNode = scrollContainerRef.current;
      if (!currentNode) {
        return;
      }

      syncViewportFromScrollNode(currentNode);
      remainingFrames -= 1;
      if (remainingFrames > 0) {
        frameId = window.requestAnimationFrame(tick);
      }
    };

    frameId = window.requestAnimationFrame(tick);
    return () => {
      if (frameId !== 0) {
        window.cancelAnimationFrame(frameId);
      }
    };
  }, [isActive, scrollContainerRef, sessionId, syncViewportFromScrollNode]);

  const shouldMeasureReaderBeforePaint = useCallback((pageIndex: number) => {
    // Keep the existing frame batching while a scroll gesture is settling.
    const sinceInput = performance.now() - lastUserScrollInputTimeRef.current;
    if (sinceInput < VIRTUALIZED_USER_SCROLL_ADJUSTMENT_COOLDOWN_MS) {
      return false;
    }
    const anchor = latestVisibleMessageAnchorRef.current;
    return isDetachedFromBottomRef.current && !!anchor && !anchor.predictedFromWheel &&
      pageIndex <= visiblePageRangeRef.current.startIndex;
  }, [visiblePageRangeRef]);

  const handlePageHeightChange = useVirtualizedConversationPageHeightChange({
    bumpLayoutVersion,
    hasQueuedReader,
    pendingDeferredLayoutAnchorRef,
    clearPendingDeferredBottomRestore,
    clearPendingDeferredLayoutTimer,
    hasUserScrollInteractionRef,
    isActive,
    isDetachedFromBottomRef,
    isMessagePrependCommitRef,
    lastNativeScrollTopRef,
    lastUserScrollInputTimeRef,
    latestVisibleMessageAnchorRef,
    layoutPageHeightsRef,
    measuredPageIdentityRef,
    pageHeightsRef,
    currentPageIdentityRef,
    renderedListRef,
    scheduleDeferredBottomRestoreLayoutVersion,
    scheduleDeferredLayoutVersion,
    scrollContainerRef,
    shouldKeepBottomAfterLayoutRef,
    userScrollAdjustmentCooldownMs:
      VIRTUALIZED_USER_SCROLL_ADJUSTMENT_COOLDOWN_MS,
    visiblePageRangeRef,
    writeScrollTopAndSyncViewport,
  });

  const handleImageSettled = (event: { target: EventTarget }) => {
    const pending = pendingDeferredLayoutAnchorRef.current;
    if (pending && pending.isCurrent?.() !== false && isAnchorImage(event.target, pending)) {
      bumpLayoutVersion();
    }
  };

  const boundApprovalDecision = useCallback(
    (messageId: string, decision: ApprovalDecision) =>
      onApprovalDecision(sessionId, messageId, decision),
    [onApprovalDecision, sessionId],
  );
  const boundMcpElicitationSubmit = useCallback(
    (messageId: string, action: McpElicitationAction, content?: JsonValue) =>
      onMcpElicitationSubmit(sessionId, messageId, action, content),
    [onMcpElicitationSubmit, sessionId],
  );
  const boundCodexAppRequestSubmit = useCallback(
    (messageId: string, result: JsonValue) =>
      onCodexAppRequestSubmit(sessionId, messageId, result),
    [onCodexAppRequestSubmit, sessionId],
  );
  if (!isActive) {
    return (
      <div
        className="virtualized-message-list"
        style={{ height: pageLayout.totalHeight }}
      />
    );
  }

  return (
    <div
      ref={renderedListRef}
      onLoadCapture={handleImageSettled}
      onErrorCapture={handleImageSettled}
      className={`virtualized-message-list${isMeasuringPostActivation ? " is-measuring-post-activation" : ""}${isBottomBoundaryRevealPending ? " is-bottom-boundary-revealing" : ""}`}
    >
      <PrependScrollSnapshot ref={prependSnapshotRef} read={prependReader ? readBeforePrepend : undefined} />
      {topSpacerHeight > 0 ? (
        <div
          className="virtualized-message-spacer"
          style={{ height: topSpacerHeight }}
        />
      ) : null}
      {mountedPages.map((page) => (
        <MeasuredPageBand
          key={page.key}
          isActive={isActive}
          page={page}
          preferImmediateHeavyRender={preferImmediateHeavyRender}
          // Restore full measured cards before native scroll clamping, but do
          // not promote overscan previews merely because they were measured.
          restoredFullMessageIds={
            (isActivatingWithMessages || isMeasuringPostActivation) &&
            pageMatchesMeasurement(page, measuredPageIdentityRef.current[page.key])
              ? measuredPageIdentityRef.current[page.key]?.fullyRenderedMessageIds
              : undefined
          }
          deferMeasurementUntilNextFrame={shouldUseEstimatedBottomViewport}
          allowDeferredHeavyActivation={allowDeferredHeavyActivation}
          renderMessageCard={renderMessageCard}
          conversationSearchMatchedItemKeys={conversationSearchMatchedItemKeys}
          conversationSearchActiveItemKey={conversationSearchActiveItemKey}
          onSearchItemMount={onConversationSearchItemMount}
          onApprovalDecision={boundApprovalDecision}
          onUserInputSubmit={onUserInputSubmit}
          pendingUserInputMessageIds={pendingUserInputMessageIds}
          onMcpElicitationSubmit={boundMcpElicitationSubmit}
          onCodexAppRequestSubmit={boundCodexAppRequestSubmit}
          onHeightChange={handlePageHeightChange}
          shouldMeasureReaderBeforePaint={shouldMeasureReaderBeforePaint}
        />
      ))}
      {bottomSpacerHeight > 0 ? (
        <div
          className="virtualized-message-spacer"
          style={{ height: bottomSpacerHeight }}
        />
      ) : null}
    </div>
  );
}
