// Owns imperative jump and layout-snapshot handles for the virtualized
// conversation list.
// Does not own rendered page bands, native scroll events, or page measurement.
// Split from: ui/src/panels/VirtualizedConversationMessageList.tsx.
import {
  useCallback,
  useLayoutEffect,
  useMemo,
  useRef,
  type MutableRefObject,
  type RefObject,
} from "react";
import { SESSION_STICKY_BOTTOM_BAND_PX } from "../scroll-position";
import { notifyMessageStackScrollWrite } from "../message-stack-scroll-sync";
import {
  VIRTUALIZED_MESSAGE_GAP_PX,
  clampVirtualizedViewportScrollTop,
} from "./conversation-virtualization";
import {
  captureFirstVisibleMountedMessageAnchor,
  estimateMessageOffsetWithinPage,
  estimatePageHeight,
  findPageIndexContainingMessage,
  findMountedMessageSlotById,
  matchingReaderMovement,
  measureMountedAnchorRestore,
  measureMountedAnchorTarget,
  retainMeasuredReaderAnchor,
  type AnchorScrollWriter,
  type MessageLocation,
  type MessagePage,
  type PendingVisibleMessageAnchor,
  type VirtualizedRange,
  type VisibleMessageAnchor,
} from "./virtualized-conversation-measurement";
import type { MountedPrependRestore } from "./virtualized-conversation-mounted-range";
import type {
  VirtualizedConversationJumpOptions,
  VirtualizedConversationLayoutMessage,
  VirtualizedConversationLayoutSnapshot,
  VirtualizedConversationMessageListHandle,
  VirtualizedConversationMessageListHandleRef,
  VirtualizedConversationViewportSnapshot,
  UserScrollKind,
  DeferredViewportAnchor,
  ViewportAnchorRestoreOptions,
} from "./virtualized-conversation-types";
import type { Message } from "../types";

type PageLayout = {
  tops: readonly number[];
  totalHeight: number;
};

type VirtualizerHandleState = {
  buildLayoutSnapshot: () => VirtualizedConversationLayoutSnapshot;
  buildViewportSnapshot: () => VirtualizedConversationViewportSnapshot;
  jumpToMessageLocation: (
    location: MessageLocation,
    options?: VirtualizedConversationJumpOptions,
  ) => boolean;
  messageLocationById: Map<string, MessageLocation>;
  messagesLength: number;
  pages: MessagePage[];
  restoreViewportAnchor: VirtualizedConversationMessageListHandle["restoreViewportAnchor"];
};

export function useVirtualizedConversationHandle({
  prependRestoreVersion,
  estimatedResidentHeightPx,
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
  retryClampedAnchor,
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
}: {
  prependRestoreVersion: MutableRefObject<number>;
  estimatedResidentHeightPx?: number;
  beginUserScrollNavigation: VirtualizedConversationMessageListHandle["beginUserScrollNavigation"];
  applyMountedPageRange: (nextRange: VirtualizedRange, options?: { flush?: boolean }) => void;
  buildWorkingMountedRangeForScrollTop: (
    scrollTop: number,
    viewportHeightPx: number,
  ) => VirtualizedRange;
  clearPendingDeferredLayoutTimer: () => void;
  clearPendingIdleCompactionTimer: () => void;
  estimateMessageHeight: (message: Message) => number;
  isActive: boolean;
  isDetachedFromBottomRef: MutableRefObject<boolean>;
  lastNativeScrollTopRef: MutableRefObject<number>;
  lastUserScrollInputTimeRef: MutableRefObject<number>;
  lastUserScrollKindRef: MutableRefObject<UserScrollKind>;
  latestVisibleMessageAnchorRef: MutableRefObject<VisibleMessageAnchor | null>;
  messageLocationById: Map<string, MessageLocation>;
  messages: Message[];
  mountedPageRangeRef: MutableRefObject<VirtualizedRange>;
  pageHeightsRef: MutableRefObject<Record<string, number>>;
  pageLayout: PageLayout;
  pages: MessagePage[];
  pendingAggressiveIdleCompactionRef: MutableRefObject<boolean>;
  pendingDeferredLayoutAnchorRef: MutableRefObject<DeferredViewportAnchor | null>;
  pendingMountedPrependRestoreRef: MutableRefObject<MountedPrependRestore | null>;
  pendingPrependedMessageAnchorRef: MutableRefObject<PendingVisibleMessageAnchor | null>;
  pendingProgrammaticBottomFollowUntilRef: MutableRefObject<number>;
  pendingProgrammaticScrollTopRef: MutableRefObject<number | null>;
  renderedListRef: RefObject<HTMLDivElement | null>;
  renderedMountedPageRange: VirtualizedRange;
  retryClampedAnchor: () => void;
  scrollContainerRef: RefObject<HTMLElement | null>;
  sessionId: string;
  setHasUserScrollInteraction: (nextValue: boolean) => void;
  shouldKeepBottomAfterLayoutRef: MutableRefObject<boolean>;
  skipNextMountedPrependRestoreRef: MutableRefObject<boolean>;
  viewportHeight: number;
  viewportScrollTop: number;
  viewportWidth: number;
  virtualizerHandleRef?: VirtualizedConversationMessageListHandleRef;
  visiblePageRange: VirtualizedRange;
  writeScrollTopAndSyncViewport: AnchorScrollWriter;
  getUserScrollGeneration: VirtualizedConversationMessageListHandle["getUserScrollGeneration"];
}) {
  const committedLayoutListenersRef = useRef(new Set<() => void>());
  const scopedAnchorRef = useRef<DeferredViewportAnchor | null>(null);
  const resolveScrollTopForMessageLocation = useCallback(
    (
      location: MessageLocation,
      options: VirtualizedConversationJumpOptions = {},
    ) => {
      const page = pages[location.pageIndex];
      if (!page) {
        return null;
      }

      const node = scrollContainerRef.current;
      const mountedSlot = findMountedMessageSlotById(
        renderedListRef.current,
        location.message.id,
      );
      let messageTop: number;
      let messageHeight: number;
      const viewportOffsetPx = options.viewportOffsetPx;
      if (node && mountedSlot) {
        if (options.preserveDetachedAuthority && viewportOffsetPx !== undefined && Number.isFinite(viewportOffsetPx)) {
          // An already mounted card can be taller than the entire estimated
          // list. Use its actual position on the first write, too.
          return measureMountedAnchorTarget(node, mountedSlot, { viewportOffsetPx }).requestedTop;
        }
        const nodeRect = node.getBoundingClientRect();
        const slotRect = mountedSlot.getBoundingClientRect();
        messageTop = node.scrollTop + (slotRect.top - nodeRect.top);
        messageHeight =
          slotRect.height > 0
            ? slotRect.height
            : estimateMessageHeight(location.message);
      } else {
        const estimatedOffsetWithinPage = estimateMessageOffsetWithinPage(
          page,
          location.pageLocalIndex,
          estimateMessageHeight,
        );
        if (estimatedOffsetWithinPage === null) {
          return null;
        }
        messageTop =
          (pageLayout.tops[location.pageIndex] ?? 0) +
          estimatedOffsetWithinPage;
        messageHeight = estimateMessageHeight(location.message);
      }

      const align = options.align ?? "center";
      let rawScrollTop = Number.isFinite(viewportOffsetPx)
        ? messageTop - viewportOffsetPx!
        : align === "start"
          ? messageTop
          : align === "end"
            ? messageTop - Math.max(viewportHeight - messageHeight, 0)
            : messageTop - Math.max((viewportHeight - messageHeight) / 2, 0);
      if (options.preserveDetachedAuthority && !mountedSlot && Number.isFinite(viewportOffsetPx)) {
        // The saved depth can exceed the entire estimated page. Bring the
        // page into the mounted range first. The deferred anchor still has
        // the full offset to apply once the actual slot is measurable.
        const pageTop = pageLayout.tops[location.pageIndex] ?? 0;
        const pageHeight = pageHeightsRef.current[page.key] ?? estimatePageHeight(page, estimateMessageHeight);
        rawScrollTop = pageTop + clampVirtualizedViewportScrollTop({
          scrollTop: rawScrollTop - pageTop,
          viewportHeight,
          totalHeight: pageHeight,
        });
      }
      return clampVirtualizedViewportScrollTop({
        scrollTop: rawScrollTop,
        viewportHeight,
        totalHeight: pageLayout.totalHeight,
      });
    },
    [
      estimateMessageHeight,
      pageHeightsRef,
      pageLayout.totalHeight,
      pageLayout.tops,
      pages,
      scrollContainerRef,
      viewportHeight,
    ],
  );

  const commitResolvedMessageLocationJump = useCallback(
    (
      node: HTMLElement,
      nextScrollTop: number,
      options: VirtualizedConversationJumpOptions,
    ) => {
      // This is the side-effecting half of a location jump. Callers must
      // resolve and validate the target before reaching it so a failed
      // restore can return without changing scroll or controller state.
      // Do not update lastNativeScrollTopRef here: restoreViewportAnchor's
      // synchronous notification needs its pre-jump value to detect the write.
      pendingProgrammaticBottomFollowUntilRef.current = Number.NEGATIVE_INFINITY;
      pendingProgrammaticScrollTopRef.current = nextScrollTop;
      pendingAggressiveIdleCompactionRef.current = true;
      pendingMountedPrependRestoreRef.current = null;
      // The resolved target already includes any newly inserted history.
      // Adding its deferred height again would undo the jump.
      pendingPrependedMessageAnchorRef.current = null;
      skipNextMountedPrependRestoreRef.current = false;
      clearPendingDeferredLayoutTimer();
      clearPendingIdleCompactionTimer();
      // Mounting the jump target can synchronously remeasure the outgoing
      // message. It must not arm a fresh retry for the position we just left.
      latestVisibleMessageAnchorRef.current = null;
      pendingDeferredLayoutAnchorRef.current = null;
      lastUserScrollKindRef.current = null;
      lastUserScrollInputTimeRef.current = Number.NEGATIVE_INFINITY;
      setHasUserScrollInteraction(false);

      const bottomTarget = Math.max(node.scrollHeight - node.clientHeight, 0);
      const targetNearBottom =
        bottomTarget - nextScrollTop < SESSION_STICKY_BOTTOM_BAND_PX;
      const preserveDetachedAuthority =
        options.preserveDetachedAuthority === true;
      shouldKeepBottomAfterLayoutRef.current = preserveDetachedAuthority
        ? false
        : targetNearBottom;
      isDetachedFromBottomRef.current = preserveDetachedAuthority
        ? true
        : !targetNearBottom;

      const nextMountedRange = buildWorkingMountedRangeForScrollTop(
        nextScrollTop,
        node.clientHeight,
      );
      if (nextMountedRange.startIndex !== mountedPageRangeRef.current.startIndex ||
        nextMountedRange.endIndex !== mountedPageRangeRef.current.endIndex) {
        applyMountedPageRange(nextMountedRange, { flush: options.flush });
      }
      writeScrollTopAndSyncViewport(
        node, nextScrollTop, preserveDetachedAuthority ? { intent: "anchor" } : undefined,
      );
      // The browser may snap or clamp the requested jump.
      pendingProgrammaticScrollTopRef.current = node.scrollTop;
    },
    [
      applyMountedPageRange,
      buildWorkingMountedRangeForScrollTop,
      clearPendingDeferredLayoutTimer,
      clearPendingIdleCompactionTimer,
      latestVisibleMessageAnchorRef,
      pendingPrependedMessageAnchorRef,
      setHasUserScrollInteraction,
      writeScrollTopAndSyncViewport,
    ],
  );

  const jumpToMessageLocation = useCallback(
    (
      location: MessageLocation,
      options: VirtualizedConversationJumpOptions = {},
    ) => {
      if (!isActive) {
        return false;
      }

      const node = scrollContainerRef.current;
      if (!node) {
        return false;
      }

      const nextScrollTop = resolveScrollTopForMessageLocation(location, options);
      if (nextScrollTop === null) {
        return false;
      }

      commitResolvedMessageLocationJump(node, nextScrollTop, options);
      // A marker jump can stay inside the mounted range. There may be no
      // subsequent layout commit to replace the old reading position.
      // Pair this capture with the actual landing even if pointer input
      // clears the one-event correction before scroll delivery.
      lastNativeScrollTopRef.current = node.scrollTop;
      latestVisibleMessageAnchorRef.current =
        captureFirstVisibleMountedMessageAnchor(renderedListRef.current, node);
      // An explicit jump supersedes the pane's queued or deferred point
      // even when the next list update beats native scroll delivery.
      virtualizerHandleRef?.onMessageJump?.(sessionId, latestVisibleMessageAnchorRef.current);
      return true;
    },
    [
      commitResolvedMessageLocationJump,
      isActive,
      lastNativeScrollTopRef,
      latestVisibleMessageAnchorRef,
      renderedListRef,
      resolveScrollTopForMessageLocation,
      scrollContainerRef,
      sessionId,
      virtualizerHandleRef,
    ],
  );

  const buildLayoutSnapshot = useCallback((): VirtualizedConversationLayoutSnapshot => {
    const snapshotMessages: VirtualizedConversationLayoutMessage[] = [];
    pages.forEach((page) => {
      let offsetWithinPage = 0;
      page.messages.forEach((message, pageLocalIndex) => {
        const estimatedHeight = estimateMessageHeight(message);
        snapshotMessages.push({
          messageId: message.id,
          messageIndex: page.startIndex + pageLocalIndex,
          pageIndex: page.pageIndex,
          type: message.type,
          author: message.author,
          estimatedTopPx:
            (pageLayout.tops[page.pageIndex] ?? 0) + offsetWithinPage,
          estimatedHeightPx: estimatedHeight,
          measuredPageHeightPx: pageHeightsRef.current[page.key] ?? null,
        });
        offsetWithinPage += estimatedHeight + VIRTUALIZED_MESSAGE_GAP_PX;
      });
    });

    return {
      sessionId,
      messageCount: messages.length,
      estimatedTotalHeightPx: pageLayout.totalHeight,
      estimatedResidentHeightPx,
      viewportTopPx: viewportScrollTop,
      viewportHeightPx: viewportHeight,
      viewportWidthPx: viewportWidth,
      isActive,
      visiblePageRange,
      mountedPageRange: renderedMountedPageRange,
      messages: snapshotMessages,
    };
  }, [
    estimatedResidentHeightPx,
    estimateMessageHeight,
    isActive,
    messages.length,
    pageLayout.totalHeight,
    pageLayout.tops,
    pages,
    renderedMountedPageRange,
    sessionId,
    viewportHeight,
    viewportScrollTop,
    viewportWidth,
    visiblePageRange,
  ]);

  const buildViewportSnapshot =
    useCallback((): VirtualizedConversationViewportSnapshot => {
      const node = isActive ? scrollContainerRef.current : null;
      const snapshotViewportHeight =
        node && node.clientHeight > 0 ? node.clientHeight : viewportHeight;
      const snapshotViewportWidth =
        node && node.clientWidth > 0 ? node.clientWidth : viewportWidth;
      const snapshotScrollHeight =
        node && node.scrollHeight > 0 ? node.scrollHeight : pageLayout.totalHeight;
      const snapshotViewportTop = clampVirtualizedViewportScrollTop({
        scrollTop: node ? node.scrollTop : viewportScrollTop,
        totalHeight: snapshotScrollHeight,
        viewportHeight: snapshotViewportHeight,
      });

      return {
        sessionId,
        messageCount: messages.length,
        windowStartMessageId: messages[0]?.id ?? null,
        windowEndMessageId: messages[messages.length - 1]?.id ?? null,
        estimatedTotalHeightPx: snapshotScrollHeight,
        viewportTopPx: snapshotViewportTop,
        viewportHeightPx: snapshotViewportHeight,
        viewportWidthPx: snapshotViewportWidth,
        isActive,
        visiblePageRange,
        mountedPageRange: renderedMountedPageRange,
      };
    }, [
      isActive,
      messages,
      pageLayout.totalHeight,
      renderedMountedPageRange,
      scrollContainerRef,
      sessionId,
      viewportHeight,
      viewportScrollTop,
      viewportWidth,
      visiblePageRange,
    ]);

  const restoreViewportAnchor = useCallback(
    (anchor: VisibleMessageAnchor, options?: ViewportAnchorRestoreOptions) => {
      const location = messageLocationById.get(anchor.messageId);
      if (!location) {
        return false;
      }
      const node = isActive ? scrollContainerRef.current : null;
      if (!node || (options && !options.isCurrent())) {
        return false;
      }

      const jumpOptions = {
        preserveDetachedAuthority: true,
        viewportOffsetPx: anchor.viewportOffsetPx,
      };
      const target = resolveScrollTopForMessageLocation(location, jumpOptions);
      if (target === null) {
        return false;
      }
      // Release the numeric fallback before a resolved identity takes the node.
      options?.beforeRestore();
      commitResolvedMessageLocationJump(node, target, jumpOptions);

      // Announce only after the jump succeeds. The synchronous listener needs
      // the pre-jump lastNativeScrollTopRef to observe the final scroll delta,
      // stamp the restored top, and arm the following native-scroll guard.
      // It also clears stale outgoing-session anchors, so install this
      // restore's deferred anchor only after notifying.
      notifyMessageStackScrollWrite(node, {
        scrollKind: "position_restore",
        restoringMessage: true,
      });

      // The initial write already honors the offset when the slot is mounted;
      // this deferred copy refines estimated geometry after its page mounts.
      const generation = getUserScrollGeneration();
      const deferredAnchor: DeferredViewportAnchor = {
        ...anchor,
        isCurrent: () =>
          getUserScrollGeneration() === generation &&
          (options?.isCurrent() ?? true),
        ...(options ? { onRestored: () => {
          scopedAnchorRef.current = null;
          options.onRestored();
        } } : {}),
      };
      scopedAnchorRef.current = options ? deferredAnchor : null;
      pendingDeferredLayoutAnchorRef.current = deferredAnchor;
      latestVisibleMessageAnchorRef.current = anchor;
      const slot = findMountedMessageSlotById(renderedListRef.current, anchor.messageId);
      if (slot) {
        const landing = measureMountedAnchorRestore(node, slot, anchor);
        deferredAnchor.measuredSlotTop = landing.slotTop;
        if (landing.restored) {
          pendingDeferredLayoutAnchorRef.current = null;
          deferredAnchor.onRestored?.();
        }
      }
      return true;
    },
    [
      isActive,
      commitResolvedMessageLocationJump,
      getUserScrollGeneration,
      messageLocationById,
      resolveScrollTopForMessageLocation,
      scrollContainerRef,
    ],
  );

  const virtualizerHandleStateRef = useRef<VirtualizerHandleState>({
    buildLayoutSnapshot,
    buildViewportSnapshot,
    jumpToMessageLocation,
    messageLocationById,
    messagesLength: messages.length,
    pages,
    restoreViewportAnchor,
  });
  useLayoutEffect(() => {
    virtualizerHandleStateRef.current = {
      buildLayoutSnapshot,
      buildViewportSnapshot,
      jumpToMessageLocation,
      messageLocationById,
      messagesLength: messages.length,
      pages,
      restoreViewportAnchor,
    };
  }, [
    buildLayoutSnapshot,
    buildViewportSnapshot,
    jumpToMessageLocation,
    messageLocationById,
    messages.length,
    pages,
    restoreViewportAnchor,
  ]);

  useLayoutEffect(() => {
    const pending = scopedAnchorRef.current;
    if (pending) {
      if (!isActive || !pending.isCurrent?.()) {
        if (pendingDeferredLayoutAnchorRef.current === pending) {
          pendingDeferredLayoutAnchorRef.current = null;
        }
        scopedAnchorRef.current = null;
      } else {
        // Passive range reconciliation may clear its generic anchor. Retain
        // this scoped request until measurement succeeds or navigation wins.
        pendingDeferredLayoutAnchorRef.current = pending;
      }
    }
    for (const listener of committedLayoutListenersRef.current) listener();
  });

  const readVirtualizerHandleState = useCallback(() => {
    return virtualizerHandleStateRef.current;
  }, []);

  const virtualizerStableHandle = useMemo<VirtualizedConversationMessageListHandle>(
    () => ({
      beginUserScrollNavigation,
      getLayoutSnapshot: () =>
        readVirtualizerHandleState().buildLayoutSnapshot(),
      getPrependRestoreVersion: () => prependRestoreVersion.current,
      getUserScrollGeneration,
      retryClampedAnchor,
      recordReaderPosition: (top, anchor, { moved, clampedSlotTop }) => {
        // Release can beat native scroll. Retire the old observation and
        // pair the chosen row with its actual landing without a scroll write
        // or navigation signal, either of which would cancel a history seek.
        if (moved) pendingDeferredLayoutAnchorRef.current = null;
        if (anchor && clampedSlotTop !== undefined) {
          // A measured drag can itself be clamped before release. Retry its
          // new point, preserving an existing scope only for stationary contact.
          pendingDeferredLayoutAnchorRef.current = retainMeasuredReaderAnchor(
            pendingDeferredLayoutAnchorRef.current, anchor, clampedSlotTop,
          );
        }
        latestVisibleMessageAnchorRef.current = anchor;
        lastNativeScrollTopRef.current = top;
        pendingProgrammaticScrollTopRef.current = null;
      },
      getUnreportedScroll: () => {
        const node = scrollContainerRef.current;
        const observed = latestVisibleMessageAnchorRef.current?.unreportedScroll;
        if (!node || !observed) return;
        // A reversal supersedes the arrival, but its direction starts at
        // the last measured position, even inside the bottom tolerance.
        return matchingReaderMovement(node, observed) ??
          captureFirstVisibleMountedMessageAnchor(renderedListRef.current, node, observed.top)?.unreportedScroll;
      },
      getViewportSnapshot: () =>
        readVirtualizerHandleState().buildViewportSnapshot(),
      jumpToMessageId: (messageId, options) => {
        const { jumpToMessageLocation, messageLocationById } =
          readVirtualizerHandleState();
        const location = messageLocationById.get(messageId);
        return location ? jumpToMessageLocation(location, options) : false;
      },
      jumpToMessageIndex: (messageIndex, options) => {
        const { jumpToMessageLocation, messagesLength, pages } =
          readVirtualizerHandleState();
        if (
          !Number.isInteger(messageIndex) ||
          messageIndex < 0 ||
          messageIndex >= messagesLength
        ) {
          return false;
        }

        const pageIndex = findPageIndexContainingMessage(pages, messageIndex);
        const page = pages[pageIndex];
        if (!page) {
          return false;
        }

        const pageLocalIndex = messageIndex - page.startIndex;
        const message = page.messages[pageLocalIndex];
        if (!message) {
          return false;
        }

        return jumpToMessageLocation(
          {
            message,
            messageIndex,
            pageIndex,
            pageLocalIndex,
          },
          options,
        );
      },
      restoreViewportAnchor: (anchor, options) =>
        readVirtualizerHandleState().restoreViewportAnchor(anchor, options),
      subscribeToCommittedLayout: (listener) => {
        committedLayoutListenersRef.current.add(listener);
        return () => { committedLayoutListenersRef.current.delete(listener); };
      },
    }),
    [
      beginUserScrollNavigation,
      getUserScrollGeneration,
      lastNativeScrollTopRef,
      latestVisibleMessageAnchorRef,
      pendingDeferredLayoutAnchorRef,
      pendingProgrammaticScrollTopRef,
      prependRestoreVersion,
      readVirtualizerHandleState,
      renderedListRef,
      retryClampedAnchor,
      scrollContainerRef,
    ],
  );

  useLayoutEffect(() => {
    if (!virtualizerHandleRef) {
      return undefined;
    }

    virtualizerHandleRef.current = virtualizerStableHandle;
    return () => {
      if (virtualizerHandleRef.current === virtualizerStableHandle) {
        virtualizerHandleRef.current = null;
      }
    };
  }, [virtualizerHandleRef, virtualizerStableHandle]);
}
