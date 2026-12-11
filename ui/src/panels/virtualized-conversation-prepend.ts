// Owns history-prepend position reconciliation for the virtualized
// conversation list. It keeps the controller component focused on range and
// input orchestration while preserving anchor and boundary authority here.
// Split from: ui/src/panels/VirtualizedConversationMessageList.tsx.

import {
  useLayoutEffect,
  type MutableRefObject,
  type RefObject,
} from "react";
import type { Message } from "../types";
import { SESSION_STICKY_BOTTOM_BAND_PX } from "../scroll-position";
import {
  clampVirtualizedViewportScrollTop,
  isScrollContainerNearBottom,
} from "./conversation-virtualization";
import {
  PREPENDED_MESSAGE_ANCHOR_RESTORE_ATTEMPTS,
  rangesEqual,
  resolvePrependedMessageCount,
} from "./virtualized-conversation-controller";
import {
  captureFirstVisibleMountedMessageAnchor,
  estimateMessageOffsetWithinPage,
  findMountedMessageSlotById,
  findPageIndexContainingMessageBoundary,
  getMountedSlotViewportOffsetPx,
  type MessageLocation,
  type MessagePage,
  type PendingVisibleMessageAnchor,
  type VirtualizedRange,
  type VisibleMessageAnchor,
} from "./virtualized-conversation-measurement";
import type { MessageWindowSnapshot } from "./virtualized-conversation-types";

type MountedPrependRestore = {
  anchor: VisibleMessageAnchor | null;
  scrollHeight: number;
  scrollTop: number;
};

export function useVirtualizedConversationPrependEffects({
  applyMountedPageRange,
  buildWorkingMountedRangeForScrollTop,
  flushPrependLayout,
  estimateMessageHeight,
  getUserScrollGeneration,
  hasUserScrollInteractionRef,
  historyPrefixCorrectionPending,
  isActive,
  isDetachedFromBottomRef,
  lastNativeScrollTopRef,
  latestVisibleMessageAnchorRef,
  layoutVersion,
  messageLocationById,
  messages,
  mountedPageRange,
  mountedPageRangeRef,
  prependRestoreVersion,
  pageLayout,
  pages,
  pendingMountedPrependRestoreRef,
  pendingPrependedBottomGapRef,
  pendingPrependedMessageAnchorRef,
  pendingPrependedTopBoundaryRef,
  previousMessageWindowRef,
  renderedListRef,
  scrollContainerRef,
  sessionId,
  tailFollowIntent = false,
  shouldKeepBottomAfterLayoutRef,
  skipNextMountedPrependRestoreRef,
  viewportHeight,
  writeScrollTopAndSyncViewport,
}: {
  applyMountedPageRange: (
    nextRange: VirtualizedRange,
    options?: { flush?: boolean },
  ) => void;
  buildWorkingMountedRangeForScrollTop: (
    scrollTop: number,
    clientHeight: number,
  ) => VirtualizedRange;
  flushPrependLayout: () => void;
  estimateMessageHeight: (message: Message) => number;
  getUserScrollGeneration: () => number;
  hasUserScrollInteractionRef: MutableRefObject<boolean>;
  historyPrefixCorrectionPending: boolean;
  isActive: boolean;
  isDetachedFromBottomRef: MutableRefObject<boolean>;
  lastNativeScrollTopRef: MutableRefObject<number>;
  latestVisibleMessageAnchorRef: MutableRefObject<VisibleMessageAnchor | null>;
  layoutVersion: number;
  messageLocationById: ReadonlyMap<string, MessageLocation>;
  messages: readonly Message[];
  mountedPageRange: VirtualizedRange;
  mountedPageRangeRef: MutableRefObject<VirtualizedRange>;
  prependRestoreVersion: MutableRefObject<number>;
  pageLayout: { tops: readonly number[]; totalHeight: number };
  pages: readonly MessagePage[];
  pendingMountedPrependRestoreRef: MutableRefObject<MountedPrependRestore | null>;
  pendingPrependedBottomGapRef: MutableRefObject<number | null>;
  pendingPrependedMessageAnchorRef: MutableRefObject<PendingVisibleMessageAnchor | null>;
  pendingPrependedTopBoundaryRef: MutableRefObject<boolean>;
  previousMessageWindowRef: MutableRefObject<MessageWindowSnapshot>;
  renderedListRef: RefObject<HTMLDivElement | null>;
  scrollContainerRef: RefObject<HTMLElement | null>;
  sessionId: string;
  tailFollowIntent?: boolean;
  shouldKeepBottomAfterLayoutRef: MutableRefObject<boolean>;
  skipNextMountedPrependRestoreRef: MutableRefObject<boolean>;
  viewportHeight: number;
  writeScrollTopAndSyncViewport: (
    node: HTMLElement,
    nextScrollTop: number,
  ) => void;
}) {
  useLayoutEffect(() => {
    const previousWindow = previousMessageWindowRef.current;
    previousMessageWindowRef.current = {
      ids: messages.map((message) => message.id),
      sessionId,
    };

    if (!isActive) {
      return;
    }

    const prependedCount = resolvePrependedMessageCount(
      previousWindow,
      messages,
      sessionId,
    );
    if (prependedCount === null) {
      return;
    }

    const node = scrollContainerRef.current;
    if (!node) {
      return;
    }

    // A bounded history window may begin midway through a global page. Locate
    // the prepend boundary from actual local page ranges, never page arithmetic.
    const prependedPageIndex = findPageIndexContainingMessageBoundary(
      pages,
      prependedCount,
    );
    const prependedPage = pages[prependedPageIndex];
    if (!prependedPage) {
      return;
    }

    const prependedOffsetWithinPage = estimateMessageOffsetWithinPage(
      prependedPage,
      prependedCount - prependedPage.startIndex,
      estimateMessageHeight,
    );
    if (prependedOffsetWithinPage === null) {
      return;
    }
    const prependedHeightPx =
      (pageLayout.tops[prependedPageIndex] ?? 0) - (pageLayout.tops[0] ?? 0) + prependedOffsetWithinPage;
    if (!Number.isFinite(prependedHeightPx) || prependedHeightPx <= 0) {
      return;
    }

    const viewportHeightPx =
      node.clientHeight > 0 ? node.clientHeight : viewportHeight;
    const shouldKeepTopBoundaryAfterPrepend =
      pendingPrependedTopBoundaryRef.current && node.scrollTop <= 1;
    pendingPrependedTopBoundaryRef.current = false;
    const pendingBottomGapAfterPrepend = pendingPrependedBottomGapRef.current;
    pendingPrependedBottomGapRef.current = null;
    if (shouldKeepTopBoundaryAfterPrepend) {
      shouldKeepBottomAfterLayoutRef.current = false;
      isDetachedFromBottomRef.current = true;
      pendingMountedPrependRestoreRef.current = null;
      skipNextMountedPrependRestoreRef.current = false;
      pendingPrependedMessageAnchorRef.current = null;
      latestVisibleMessageAnchorRef.current = null;
      flushPrependLayout();
      const nextMountedRange = buildWorkingMountedRangeForScrollTop(
        0,
        node.clientHeight,
      );
      if (!rangesEqual(mountedPageRangeRef.current, nextMountedRange)) {
        applyMountedPageRange(nextMountedRange);
      }
      writeScrollTopAndSyncViewport(node, 0);
      lastNativeScrollTopRef.current = 0;
      return;
    }

    const shouldPreserveBottomGapAfterPrepend =
      pendingBottomGapAfterPrepend !== null &&
      pendingBottomGapAfterPrepend >= 0 &&
      pendingBottomGapAfterPrepend <= Math.max(viewportHeightPx * 1.5, 72);
    const hasUnsyncedScrollTop =
      Math.abs(node.scrollTop - lastNativeScrollTopRef.current) > 1;
    const preservedAnchor = hasUnsyncedScrollTop
      ? null
      : latestVisibleMessageAnchorRef.current;
    const preservedAnchorSlot = preservedAnchor
      ? findMountedMessageSlotById(
          renderedListRef.current,
          preservedAnchor.messageId,
        )
      : null;
    const estimatedTargetScrollTop = node.scrollTop + prependedHeightPx;
    const targetScrollTop = shouldPreserveBottomGapAfterPrepend
      ? clampVirtualizedViewportScrollTop({
          scrollTop:
            pageLayout.totalHeight -
            viewportHeightPx -
            pendingBottomGapAfterPrepend,
          totalHeight: pageLayout.totalHeight,
          viewportHeight: viewportHeightPx,
        })
      : preservedAnchor && preservedAnchorSlot
        ? Math.max(
            node.scrollTop +
              getMountedSlotViewportOffsetPx(node, preservedAnchorSlot) -
              preservedAnchor.viewportOffsetPx,
            0,
          )
        : clampVirtualizedViewportScrollTop({
            scrollTop: estimatedTargetScrollTop,
            totalHeight: pageLayout.totalHeight,
            viewportHeight: viewportHeightPx,
          });
    // Missing-prefix estimates cannot detach a pane whose owner still follows
    // the global tail. Its physical bottom remains authoritative during load.
    const followsGlobalTail =
      tailFollowIntent && !hasUserScrollInteractionRef.current &&
      (pageLayout.tops[0] ?? 0) > 0;
    const targetNearBottom =
      followsGlobalTail ||
      pageLayout.totalHeight - (targetScrollTop + viewportHeightPx) <
        SESSION_STICKY_BOTTOM_BAND_PX;
    const preserveDetachedScroll =
      !followsGlobalTail &&
      (hasUserScrollInteractionRef.current ||
        isDetachedFromBottomRef.current ||
        !isScrollContainerNearBottom(node));
    shouldKeepBottomAfterLayoutRef.current =
      targetNearBottom && !preserveDetachedScroll;
    isDetachedFromBottomRef.current =
      preserveDetachedScroll || !targetNearBottom;
    pendingMountedPrependRestoreRef.current = null;
    // Preserve any user-scroll skip intent so the next mounted-range prepend
    // restore can still consume it.
    flushPrependLayout();
    pendingPrependedMessageAnchorRef.current =
      preservedAnchor && !shouldPreserveBottomGapAfterPrepend
        ? {
            ...preservedAnchor,
            remainingAttempts: PREPENDED_MESSAGE_ANCHOR_RESTORE_ATTEMPTS,
            userScrollGeneration: getUserScrollGeneration(),
          }
        : null;

    const preservedAnchorLocation =
      preservedAnchor && !shouldPreserveBottomGapAfterPrepend
        ? messageLocationById.get(preservedAnchor.messageId)
        : undefined;
    const nextMountedRange =
      preservedAnchor &&
      !shouldPreserveBottomGapAfterPrepend &&
      preservedAnchorLocation
        ? {
            startIndex: Math.max(preservedAnchorLocation.pageIndex - 3, 0),
            endIndex: Math.min(
              preservedAnchorLocation.pageIndex + 5,
              pages.length,
            ),
          }
        : buildWorkingMountedRangeForScrollTop(
            targetScrollTop,
            node.clientHeight,
          );
    const mountedRangeWillChange = !rangesEqual(
      mountedPageRangeRef.current,
      nextMountedRange,
    );
    if (mountedRangeWillChange) {
      applyMountedPageRange(nextMountedRange);
    }

    if (
      preservedAnchor &&
      !shouldPreserveBottomGapAfterPrepend &&
      (mountedRangeWillChange || !preservedAnchorSlot)
    ) {
      // The anchor restore waits for its pages to mount. Keep the estimated
      // compensation with it, so newer input or a missing slot still keeps
      // the viewport on its content instead of shifting by the prepend.
      if (pendingPrependedMessageAnchorRef.current) {
        pendingPrependedMessageAnchorRef.current = {
          ...pendingPrependedMessageAnchorRef.current,
          fallbackScrollDeltaPx: targetScrollTop - node.scrollTop,
        };
      }
      return;
    }

    writeScrollTopAndSyncViewport(node, targetScrollTop);
    lastNativeScrollTopRef.current = targetScrollTop;
  }, [
    applyMountedPageRange,
    buildWorkingMountedRangeForScrollTop,
    flushPrependLayout,
    estimateMessageHeight,
    getUserScrollGeneration,
    isActive,
    messageLocationById,
    messages,
    pageLayout.totalHeight,
    pageLayout.tops,
    pages,
    scrollContainerRef,
    sessionId,
    tailFollowIntent,
    viewportHeight,
    writeScrollTopAndSyncViewport,
  ]);

  useLayoutEffect(() => {
    const pendingAnchor = pendingPrependedMessageAnchorRef.current;
    if (!pendingAnchor) {
      return;
    }

    const applyFallbackCompensation = () => {
      const node = scrollContainerRef.current;
      const delta = pendingAnchor.fallbackScrollDeltaPx;
      if (!node || delta === undefined || Math.abs(delta) < 1) {
        return;
      }
      // The live scrollTop already carries any newer input; adding the
      // prepend's height keeps that input and the content together.
      writeScrollTopAndSyncViewport(node, Math.max(node.scrollTop + delta, 0));
      lastNativeScrollTopRef.current = node.scrollTop;
    };

    if (pendingAnchor.userScrollGeneration !== getUserScrollGeneration()) {
      // A later wheel, key, thumb drag, or navigation owns the viewport now.
      // Replaying the pre-prepend anchor would visibly undo that newer input,
      // but the prepend's own height must still be compensated.
      pendingPrependedMessageAnchorRef.current = null;
      if (isActive) {
        applyFallbackCompensation();
      }
      return;
    }

    if (!isActive) {
      pendingPrependedMessageAnchorRef.current = null;
      return;
    }

    const node = scrollContainerRef.current;
    if (!node) {
      return;
    }

    const anchorSlot = findMountedMessageSlotById(
      renderedListRef.current,
      pendingAnchor.messageId,
    );
    if (!anchorSlot) {
      if (pendingAnchor.remainingAttempts > 1) {
        pendingPrependedMessageAnchorRef.current = {
          ...pendingAnchor,
          remainingAttempts: pendingAnchor.remainingAttempts - 1,
        };
      } else {
        pendingPrependedMessageAnchorRef.current = null;
        latestVisibleMessageAnchorRef.current = null;
        applyFallbackCompensation();
      }
      return;
    }

    pendingPrependedMessageAnchorRef.current = null;
    const targetScrollTop = Math.max(
      node.scrollTop +
        (anchorSlot.getBoundingClientRect().top -
          node.getBoundingClientRect().top) -
        pendingAnchor.viewportOffsetPx,
      0,
    );
    writeScrollTopAndSyncViewport(node, targetScrollTop);
    lastNativeScrollTopRef.current = targetScrollTop;
    prependRestoreVersion.current += 1;
    flushPrependLayout();
  }, [
    flushPrependLayout,
    getUserScrollGeneration,
    isActive,
    layoutVersion,
    mountedPageRange,
    prependRestoreVersion,
    scrollContainerRef,
    writeScrollTopAndSyncViewport,
  ]);

  // The history hook can shift the loaded rows to the viewport edge after
  // the native scroll listener captured its anchor, without a range change.
  const historyBeforePx = pageLayout.tops[0] ?? 0;
  useLayoutEffect(() => {
    if (!isActive || pendingPrependedMessageAnchorRef.current || historyPrefixCorrectionPending) {
      return;
    }

    const node = scrollContainerRef.current;
    if (!node) {
      latestVisibleMessageAnchorRef.current = null;
      return;
    }

    const nextAnchor = captureFirstVisibleMountedMessageAnchor(
      renderedListRef.current,
      node,
    );
    if (nextAnchor) {
      latestVisibleMessageAnchorRef.current = nextAnchor;
    }
  }, [historyBeforePx, historyPrefixCorrectionPending, isActive, layoutVersion, mountedPageRange, scrollContainerRef]);
}
