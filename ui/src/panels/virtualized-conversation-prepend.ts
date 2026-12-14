// Owns history-prepend position reconciliation for the virtualized
// conversation list. It keeps the controller component focused on range and
// input orchestration while preserving anchor and boundary authority here.
// Split from: ui/src/panels/VirtualizedConversationMessageList.tsx.

import {
  Component,
  useCallback,
  useLayoutEffect,
  useRef,
  type MutableRefObject,
  type RefObject,
} from "react";
import type { Message } from "../types";
import {
  notifyMessageStackReaderMovement,
  peekMessageStackVirtualizerPositionCorrection,
  requestMessageStackReaderArrival,
} from "../message-stack-scroll-sync";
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
  classifyMountedMessageAnchorClamp,
  estimateMessageOffsetWithinPage,
  findMountedMessageSlotById,
  findPageIndexContainingMessageBoundary,
  isOwnedReaderArrival,
  matchingReaderMovement,
  measureMountedAnchorTarget,
  movedFromReaderPosition,
  retainMeasuredReaderAnchor,
  type AnchorScrollWriter,
  type MessageLocation,
  type MessagePage,
  type PendingVisibleMessageAnchor,
  type VirtualizedRange,
  type VisibleMessageAnchor,
} from "./virtualized-conversation-measurement";
import type { DeferredViewportAnchor, MessageWindowSnapshot } from "./virtualized-conversation-types";

// A prepend can beat both scroll and resize delivery. Only the pre-mutation
// DOM still has the row, scroll range and possible clamp of the last move.
type PrependViewport = {
  moved: boolean;
  movement: VisibleMessageAnchor["unreportedScroll"];
  arrivalTop: number | undefined;
};
type PrependSnapshotProps = { read?: () => PrependViewport | null };

export class PrependScrollSnapshot extends Component<PrependSnapshotProps, unknown, PrependViewport> {
  viewport: PrependViewport | null = null;

  getSnapshotBeforeUpdate() {
    return this.props.read?.() ?? null;
  }

  componentDidUpdate(_props: PrependSnapshotProps, _state: unknown, viewport?: PrependViewport) {
    this.viewport = viewport ?? null;
  }

  render() { return null; }
}

type MountedPrependRestore = {
  anchor: VisibleMessageAnchor | null;
  scrollHeight: number;
  scrollTop: number;
};

// The pending offset may still point deep inside an unloaded card. Only
// the change in the slot's measured position belongs to the prepend.
function measurePrependTarget(
  node: HTMLElement,
  slot: HTMLElement,
  anchor: VisibleMessageAnchor,
  movedReader: PendingVisibleMessageAnchor["movedReader"],
) {
  if (!movedReader || matchingReaderMovement(node, anchor.unreportedScroll)) {
    return measureMountedAnchorTarget(node, slot, anchor).requestedTop;
  }
  const currentSlotTop = node.scrollTop + slot.getBoundingClientRect().top - node.getBoundingClientRect().top;
  return Math.max(0, node.scrollTop + (currentSlotTop - movedReader.slotTop));
}

export function mountedRangeForPrependedReader(pageIndex: number, pageCount: number) {
  return {
    startIndex: Math.max(pageIndex - 3, 0),
    endIndex: Math.min(pageIndex + 5, pageCount),
  };
}

export function useVirtualizedConversationPrependEffects({
  advanceUserScrollGeneration,
  applyMountedPageRange,
  buildWorkingMountedRangeForScrollTop,
  flushPrependLayout,
  estimateMessageHeight,
  getUserScrollGeneration,
  getPendingRestoreMessageId,
  hasQueuedReader,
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
  pendingDeferredLayoutAnchorRef,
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
  advanceUserScrollGeneration: () => void;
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
  getPendingRestoreMessageId?: () => string | undefined;
  hasQueuedReader?: () => boolean;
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
  pendingDeferredLayoutAnchorRef: MutableRefObject<DeferredViewportAnchor | null>;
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
  writeScrollTopAndSyncViewport: AnchorScrollWriter;
}) {
  const applyMeasuredPrepend = useCallback((
    node: HTMLElement, top: number, anchor: VisibleMessageAnchor,
    moved: PendingVisibleMessageAnchor["movedReader"],
  ) => {
    let point = anchor;
    if (moved) {
      // If native delivery and measurement are both pending, the old
      // extent and slot describe the drag. The prepend can change both.
      const measured = matchingReaderMovement(node, anchor.unreportedScroll);
      const ownedArrival = measured?.ownedArrival ?? (moved.arrivalTop === node.scrollTop);
      const delta = measured?.deltaPx ?? node.scrollTop - moved.origin;
      if (ownedArrival && requestMessageStackReaderArrival(node, delta)) return;
      point = measured?.anchor ?? {
        messageId: anchor.messageId, viewportOffsetPx: moved.slotTop - node.scrollTop,
      };
    }
    writeScrollTopAndSyncViewport(node, top, { intent: "anchor", preservedAnchor: point });
    lastNativeScrollTopRef.current = node.scrollTop;
    if (moved) {
      // The inserted height can exactly cancel the move. A matching numeric
      // top would then hide the new reading point from the pane.
      // A shorter stack can clamp the prepend. Keep the measured depth
      // alongside the actual landing until the stack can show it again.
      const adopted = pendingDeferredLayoutAnchorRef.current
        ? point
        : captureFirstVisibleMountedMessageAnchor(renderedListRef.current, node);
      latestVisibleMessageAnchorRef.current = adopted;
      notifyMessageStackReaderMovement(node, adopted, undefined);
    }
  }, [
    lastNativeScrollTopRef, latestVisibleMessageAnchorRef, pendingDeferredLayoutAnchorRef,
    renderedListRef, writeScrollTopAndSyncViewport,
  ]);

  const prependSnapshotRef = useRef<PrependScrollSnapshot>(null);
  function readBeforePrepend(): PrependViewport | null {
    const node = scrollContainerRef.current;
    if (!node) return null;
    const observed = pendingDeferredLayoutAnchorRef.current
      ? undefined : latestVisibleMessageAnchorRef.current?.unreportedScroll;
    const origin = observed?.top ?? peekMessageStackVirtualizerPositionCorrection(node) ?? lastNativeScrollTopRef.current;
    const moved = movedFromReaderPosition(node, origin);
    // A reversal starts at the last observed top. A passive clamp keeps
    // the observed depth and direction paired with the reachable top.
    const movement = moved
      ? captureFirstVisibleMountedMessageAnchor(renderedListRef.current, node, origin)?.unreportedScroll
      : observed && { ...observed, top: node.scrollTop };
    // A spacer-only viewport has no row to carry the observed arrival.
    const arrivalTop = moved && !movement && isOwnedReaderArrival(node) ? node.scrollTop : undefined;
    return { moved, movement, arrivalTop };
  }

  useLayoutEffect(() => {
    const previousWindow = previousMessageWindowRef.current;
    const node = isActive ? scrollContainerRef.current : null;
    previousMessageWindowRef.current = {
      ids: messages.map((message) => message.id),
      sessionId,
    };

    if (!node) {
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
      lastNativeScrollTopRef.current = node.scrollTop;
      return;
    }

    // A native move can beat its scroll event. Retire both copies of the
    // deferred restore before our own write masks that movement.
    const pending = pendingDeferredLayoutAnchorRef.current;
    const reader = pending ?? latestVisibleMessageAnchorRef.current;
    const lastTop = peekMessageStackVirtualizerPositionCorrection(node) ?? lastNativeScrollTopRef.current;
    let movedReader: PendingVisibleMessageAnchor["movedReader"];
    const before = prependSnapshotRef.current?.viewport;
    const observed = pending ? undefined : reader?.unreportedScroll;
    const measured = before ? before.movement : matchingReaderMovement(node, observed);
    const moved = before?.moved ?? movedFromReaderPosition(node, lastTop);
    if (isDetachedFromBottomRef.current && reader && !reader.predictedFromWheel &&
        (observed || moved)) {
      const origin = observed?.top ?? lastTop;
      const slotTop = measured ? measured.top + measured.anchor.viewportOffsetPx
        : pending ? pending.measuredSlotTop : origin + reader.viewportOffsetPx;
      if (slotTop !== undefined) {
        movedReader = { slotTop, origin, arrivalTop: before?.arrivalTop };
      }
      latestVisibleMessageAnchorRef.current = null;
      if (pending) {
        pendingDeferredLayoutAnchorRef.current = null;
        advanceUserScrollGeneration();
      }
    }
    // The pane restores a queued prompt or newly available message by
    // identity. Never move it first using the history-only height estimate.
    const pendingId = getPendingRestoreMessageId?.();
    if (!movedReader && !moved &&
        (hasQueuedReader?.() || (pendingId !== undefined && messageLocationById.has(pendingId)))) {
      pendingMountedPrependRestoreRef.current = null;
      pendingPrependedMessageAnchorRef.current = null;
      flushPrependLayout();
      return;
    }
    const shouldPreserveBottomGapAfterPrepend =
      !movedReader &&
      pendingBottomGapAfterPrepend !== null &&
      pendingBottomGapAfterPrepend >= 0 &&
      pendingBottomGapAfterPrepend <= Math.max(viewportHeightPx * 1.5, 72);
    // A passive clamp can precede this commit even after native delivery.
    // Keep the reader on the same slot, including when a later observation
    // of the clamped viewport has a different first visible message.
    const hasUnsyncedScrollTop = moved && Math.abs(node.scrollTop - lastTop) > 1;
    const preservedAnchor = movedReader && measured
      ? { ...measured.anchor, unreportedScroll: measured }
      : movedReader ? reader : hasUnsyncedScrollTop ? null : latestVisibleMessageAnchorRef.current;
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
        ? measurePrependTarget(node, preservedAnchorSlot, preservedAnchor, movedReader)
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
            movedReader,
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
        ? mountedRangeForPrependedReader(preservedAnchorLocation.pageIndex, pages.length)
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

    // The first prepend commit already mounts the detached reader's new
    // page. Resolve movement there before the pane retries a missing row.
    if (
      preservedAnchor &&
      !shouldPreserveBottomGapAfterPrepend &&
      ((mountedRangeWillChange && !movedReader) || !preservedAnchorSlot)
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

    if (preservedAnchor && preservedAnchorSlot && !shouldPreserveBottomGapAfterPrepend) {
      // A later layout may refine a saved anchor, but the displacement of
      // a moved reader has already been accounted for in this write.
      if (movedReader) pendingPrependedMessageAnchorRef.current = null;
      applyMeasuredPrepend(node, targetScrollTop, preservedAnchor, movedReader);
    } else {
      writeScrollTopAndSyncViewport(node, targetScrollTop);
      lastNativeScrollTopRef.current = node.scrollTop;
    }
  }, [
    advanceUserScrollGeneration,
    applyMeasuredPrepend,
    applyMountedPageRange,
    buildWorkingMountedRangeForScrollTop,
    flushPrependLayout,
    estimateMessageHeight,
    getUserScrollGeneration,
    getPendingRestoreMessageId,
    hasQueuedReader,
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
    const targetScrollTop = measurePrependTarget(node, anchorSlot, pendingAnchor, pendingAnchor.movedReader);
    applyMeasuredPrepend(node, targetScrollTop, pendingAnchor, pendingAnchor.movedReader);
    prependRestoreVersion.current += 1;
    flushPrependLayout();
  }, [
    applyMeasuredPrepend,
    flushPrependLayout,
    getUserScrollGeneration,
    isActive,
    layoutVersion,
    mountedPageRange,
    prependRestoreVersion,
    scrollContainerRef,
    writeScrollTopAndSyncViewport,
  ]);

  const historyBeforePx = pageLayout.tops[0] ?? 0;

  // The history hook can shift the loaded rows to the viewport edge after
  // the native scroll listener captured its anchor, without a range change.
  useLayoutEffect(() => {
    if (!isActive || pendingPrependedMessageAnchorRef.current || historyPrefixCorrectionPending) {
      return;
    }

    const node = scrollContainerRef.current;
    if (!node) {
      latestVisibleMessageAnchorRef.current = null;
      return;
    }

    // The identity restore runs later in this commit. Its current target is
    // authoritative until it lands; capturing the provisional DOM here would
    // leave subsequent page measurements anchored to the pre-restore layout.
    const pendingIdentityRestore = pendingDeferredLayoutAnchorRef.current;
    if (pendingIdentityRestore && pendingIdentityRestore.isCurrent?.() !== false) {
      return;
    }
    const lastTop = peekMessageStackVirtualizerPositionCorrection(node) ?? lastNativeScrollTopRef.current;
    if (hasQueuedReader?.() && !movedFromReaderPosition(node, lastTop)) {
      // Growth can temporarily expose the preceding row before the pane
      // puts the prompt back. That row is not a new reading position.
      latestVisibleMessageAnchorRef.current = null;
      return;
    }
    const clamp = isDetachedFromBottomRef.current ? classifyMountedMessageAnchorClamp(
      renderedListRef.current, node, latestVisibleMessageAnchorRef.current, lastTop,
    ) : null;
    if (clamp?.kind === "clamped") {
      // A resize commit can precede the native scroll. Arm the same retry
      // here so even coalesced scroll events preserve the reader's offset.
      pendingDeferredLayoutAnchorRef.current = retainMeasuredReaderAnchor(null, clamp.anchor, clamp.slotTop);
      return;
    }
    const nextAnchor = captureFirstVisibleMountedMessageAnchor(
      renderedListRef.current,
      node,
      lastTop,
      latestVisibleMessageAnchorRef.current?.unreportedScroll,
    );
    if (nextAnchor) {
      // Replacing several measured pages with rounded spacers can shift a
      // restored slot in subpixel steps. Keep the original reference until
      // the reader moves so those steps are measured together.
      const previous = latestVisibleMessageAnchorRef.current;
      if (isDetachedFromBottomRef.current && !hasUserScrollInteractionRef.current &&
          node.scrollTop === lastTop && previous?.messageId === nextAnchor.messageId &&
          !previous.predictedFromWheel && !previous.unreportedScroll) return;
      latestVisibleMessageAnchorRef.current = nextAnchor;
    }
  }, [
    hasQueuedReader,
    historyBeforePx,
    historyPrefixCorrectionPending,
    isActive,
    layoutVersion,
    mountedPageRange,
    pendingDeferredLayoutAnchorRef,
    scrollContainerRef,
    viewportHeight,
  ]);

  return { readBeforePrepend, prependSnapshotRef };
}
