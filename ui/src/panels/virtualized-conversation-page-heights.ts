// Owns measured page-height updates for the virtualized conversation list.
// Does not own page rendering, range scheduling, or scroll event listeners.
// Split from: ui/src/panels/VirtualizedConversationMessageList.tsx.
import {
  type MutableRefObject,
  type RefObject,
} from "react";
import { flushSync } from "react-dom";
import {
  ANCHOR_TOLERANCE_PX,
  notifyMessageStackReaderLanding,
  peekMessageStackVirtualizerPositionCorrection,
  requestMessageStackBottomRepin,
  requestMessageStackReaderArrival,
} from "../message-stack-scroll-sync";
import { isScrollContainerNearBottom } from "./conversation-virtualization";
import {
  captureFirstVisibleMountedMessageAnchor,
  DEFERRED_CONTENT_PENDING_SELECTOR,
  doesMountedPageIntersectViewport,
  findMountedMessageSlotById,
  messageAnchorContentPending,
  messageAnchorPointWasRemoved,
  movedFromReaderPosition,
  reachableReaderOffset,
  retainMeasuredReaderAnchor,
  type AnchorScrollWriter,
  type PageMeasurementIdentity,
  type VirtualizedRange,
  type VisibleMessageAnchor,
} from "./virtualized-conversation-measurement";
import type { DeferredViewportAnchor } from "./virtualized-conversation-types";
import { useCommittedRef } from "./use-committed-ref";
import { useStableEvent } from "./use-stable-event";

const MESSAGE_SLOT_SELECTOR = ".virtualized-message-slot[data-message-id]";
const PROVENANCE_SCAN_SELECTOR =
  `${MESSAGE_SLOT_SELECTOR}, ${DEFERRED_CONTENT_PENDING_SELECTOR}`;

/**
 * Returns the ids of the page's message slots whose content is fully
 * rendered: every slot with a `data-message-id`, in document order, except a
 * slot with a pending deferred-content marker anywhere below it. One subtree
 * query finds slots and markers together; each marker then excludes every
 * slot it sits inside (not the slot it is on). When the ids equal `previous`,
 * `previous` itself is returned so repeated measurements allocate nothing.
 */
export function collectFullyRenderedMessageIds(
  pageNode: Element,
  previous?: readonly string[],
): readonly string[] {
  const slots: HTMLElement[] = [];
  let pendingSlots: Set<Element> | null = null;
  for (const element of pageNode.querySelectorAll<HTMLElement>(
    PROVENANCE_SCAN_SELECTOR,
  )) {
    if (element.matches(MESSAGE_SLOT_SELECTOR)) {
      slots.push(element);
    }
    if (!element.matches(DEFERRED_CONTENT_PENDING_SELECTOR)) {
      continue;
    }
    let ancestorSlot = element.parentElement?.closest(MESSAGE_SLOT_SELECTOR);
    while (
      ancestorSlot &&
      ancestorSlot !== pageNode &&
      pageNode.contains(ancestorSlot)
    ) {
      pendingSlots ??= new Set();
      pendingSlots.add(ancestorSlot);
      ancestorSlot = ancestorSlot.parentElement?.closest(MESSAGE_SLOT_SELECTOR);
    }
  }

  let ids: string[] | null = null;
  let count = 0;
  for (const slot of slots) {
    if (pendingSlots?.has(slot)) {
      continue;
    }
    const messageId = slot.dataset.messageId!;
    if (ids === null && previous?.[count] !== messageId) {
      ids = previous ? previous.slice(0, count) : [];
    }
    ids?.push(messageId);
    count += 1;
  }
  if (ids !== null) {
    return ids;
  }
  // Every id so far matched `previous`; it is reusable unless it is longer.
  if (previous !== undefined && previous.length === count) {
    return previous;
  }
  return (previous ?? []).slice(0, count);
}

export function shouldFlushVirtualizedPageHeightLayout({
  flushLayout,
  hasUserScrollInteraction,
  isInUserScrollCooldown,
  shouldKeepBottom,
}: {
  flushLayout: boolean;
  hasUserScrollInteraction: boolean;
  isInUserScrollCooldown: boolean;
  shouldKeepBottom: boolean;
}) {
  return (
    flushLayout &&
    shouldKeepBottom &&
    !hasUserScrollInteraction &&
    !isInUserScrollCooldown
  );
}

export function useVirtualizedConversationPageHeightChange({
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
  userScrollAdjustmentCooldownMs,
  visiblePageRangeRef,
  writeScrollTopAndSyncViewport,
}: {
  bumpLayoutVersion: () => void;
  hasQueuedReader?: () => boolean;
  pendingDeferredLayoutAnchorRef?: MutableRefObject<DeferredViewportAnchor | null>;
  clearPendingDeferredBottomRestore: () => void;
  clearPendingDeferredLayoutTimer: () => void;
  hasUserScrollInteractionRef: MutableRefObject<boolean>;
  isActive: boolean;
  isDetachedFromBottomRef: MutableRefObject<boolean>;
  isMessagePrependCommitRef: MutableRefObject<boolean>;
  lastNativeScrollTopRef: MutableRefObject<number>;
  lastUserScrollInputTimeRef: MutableRefObject<number>;
  latestVisibleMessageAnchorRef: MutableRefObject<VisibleMessageAnchor | null>;
  layoutPageHeightsRef: MutableRefObject<Record<string, number>>;
  measuredPageIdentityRef: MutableRefObject<
    Record<string, PageMeasurementIdentity>
  >;
  pageHeightsRef: MutableRefObject<Record<string, number>>;
  currentPageIdentityRef: MutableRefObject<
    Record<string, PageMeasurementIdentity>
  >;
  renderedListRef: RefObject<HTMLDivElement | null>;
  scheduleDeferredBottomRestoreLayoutVersion: (delayMs: number) => void;
  scheduleDeferredLayoutVersion: (delayMs: number) => void;
  scrollContainerRef: RefObject<HTMLElement | null>;
  shouldKeepBottomAfterLayoutRef: MutableRefObject<boolean>;
  userScrollAdjustmentCooldownMs: number;
  visiblePageRangeRef: MutableRefObject<VirtualizedRange>;
  writeScrollTopAndSyncViewport: AnchorScrollWriter;
}) {
  const isActiveRef = useCommittedRef(isActive);

  function correctDetachedAnchor(
    node: HTMLElement | null, pageIndex: number, layoutHeightDelta: number,
    preservedAnchor = latestVisibleMessageAnchorRef.current,
  ) {
    const latestVisiblePageRange = visiblePageRangeRef.current;
    // A mounted page at or above the viewport can finish measuring well after a
    // bounded history prepend first restores the visible message anchor.
    // Compare the anchor's live DOM offset with the offset captured by the
    // scroll path; this handles both whole pages above the viewport and growth
    // above the anchor inside the first visible page. Fall back to the page
    // height delta only when that anchor is not mounted. The custom virtualizer
    // owns this correction, so CSS disables native overflow anchoring.
    // A layout capture can already reflect a move whose scroll event
    // hasn't arrived. Only correct the point measured at the current top.
    const lastTop = preservedAnchor?.unreportedScroll?.top ??
      (node && peekMessageStackVirtualizerPositionCorrection(node)) ??
      lastNativeScrollTopRef.current;
    if (
      node &&
      isActiveRef.current &&
      !isMessagePrependCommitRef.current &&
      pageIndex <= latestVisiblePageRange.startIndex &&
      // The pane measures the prompt directly. Applying a row offset or
      // a page delta here would compensate the same growth a second time.
      !hasQueuedReader?.() &&
      (hasUserScrollInteractionRef.current ||
        isDetachedFromBottomRef.current ||
        !isScrollContainerNearBottom(node))
    ) {
      if (movedFromReaderPosition(node, lastTop)) {
        // Equal rounded heights need no layout commit. Keep the new point
        // available to the next measurement before the scroll event.
        if (
          isDetachedFromBottomRef.current &&
          !pendingDeferredLayoutAnchorRef?.current &&
          !preservedAnchor?.predictedFromWheel
        ) {
          const reader = captureFirstVisibleMountedMessageAnchor(
            renderedListRef.current, node, lastTop,
          );
          if (reader) latestVisibleMessageAnchorRef.current = reader;
        }
        return;
      }
      // A browser clamp can erase the measured arrival without displacing
      // the slot. Otherwise wait for a write, scroll or tab departure so a
      // later move can still supersede the observation.
      const movement = preservedAnchor?.unreportedScroll;
      if (movement?.ownedArrival && movement.top !== node.scrollTop &&
          requestMessageStackReaderArrival(node, movement.deltaPx)) return;
      const preservedAnchorSlot = preservedAnchor
        ? findMountedMessageSlotById(renderedListRef.current, preservedAnchor.messageId)
        : null;
      // After a clamp, only a mounted slot gives the remaining displacement.
      // Applying a full page delta would count the browser's movement twice.
      if (Math.abs(node.scrollTop - lastTop) > ANCHOR_TOLERANCE_PX &&
          (!preservedAnchorSlot || preservedAnchor?.predictedFromWheel)) return;
      let correction = 0;
      let provisional = false;
      if (preservedAnchor && preservedAnchorSlot) {
        const rect = preservedAnchorSlot.getBoundingClientRect();
        const currentOffset = rect.top - node.getBoundingClientRect().top;
        const savedOffset = preservedAnchor.viewportOffsetPx;
        // Compaction above the reader still needs its upward correction,
        // even if the anchored message also shrank. Only discard a forward
        // seek through later output to a point removed by a shorter card.
        if (messageAnchorPointWasRemoved(preservedAnchorSlot, preservedAnchor, rect.height)) {
          // A settled card can reflow past the reader without a loading
          // marker. Let the pane keep its last viewport before recapturing.
          if (!pendingDeferredLayoutAnchorRef?.current && !preservedAnchor.predictedFromWheel &&
              isDetachedFromBottomRef.current) {
            notifyMessageStackReaderLanding(node, preservedAnchor, "removed");
            if (latestVisibleMessageAnchorRef.current !== preservedAnchor) return;
          }
          correction = Math.min(0, currentOffset - savedOffset);
          if (currentOffset > savedOffset) {
            latestVisibleMessageAnchorRef.current =
              captureFirstVisibleMountedMessageAnchor(renderedListRef.current, node);
          }
        } else {
          const reachable = reachableReaderOffset(
            preservedAnchorSlot, savedOffset, rect.height, node.clientHeight,
          );
          correction = currentOffset - reachable;
          // A settled message can reload with a placeholder that still
          // contains the point, then shrink past it on the next measurement.
          if (reachable !== savedOffset || (
            isDetachedFromBottomRef.current && !preservedAnchor.predictedFromWheel &&
            messageAnchorContentPending(preservedAnchorSlot, preservedAnchor, rect.top)
          )) {
            provisional = true;
          }
        }
        if (pendingDeferredLayoutAnchorRef && isDetachedFromBottomRef.current &&
            (provisional || pendingDeferredLayoutAnchorRef.current)) {
          pendingDeferredLayoutAnchorRef.current = retainMeasuredReaderAnchor(
            pendingDeferredLayoutAnchorRef.current, preservedAnchor, node.scrollTop + currentOffset,
          );
        }
      } else if (pageIndex < latestVisiblePageRange.startIndex) {
        correction = layoutHeightDelta;
      }
      if (Math.abs(correction) > ANCHOR_TOLERANCE_PX) {
        writeScrollTopAndSyncViewport(
          node,
          Math.max(node.scrollTop + correction, 0),
          { intent: "anchor", preservedAnchor: provisional || !preservedAnchorSlot ? null : preservedAnchor },
        );
        // ResizeObserver can report multiple page refinements in one delivery.
        // The matching native scroll event is queued only after this callback,
        // so keep the synchronous reference aligned with our anchor write.
        // Otherwise the first correction makes the second page look like an
        // unrelated scroll and leaves a small uncompensated viewport shift.
        lastNativeScrollTopRef.current = node.scrollTop;
      }
      if (provisional && preservedAnchor && pendingDeferredLayoutAnchorRef && isDetachedFromBottomRef.current) {
        notifyMessageStackReaderLanding(node, pendingDeferredLayoutAnchorRef.current ?? preservedAnchor, "limited");
      }
    }
  }

  const handlePageHeightChange = (
    pageKey: string,
    pageIndex: number,
    nextHeight: number,
    pageNode?: HTMLElement | null,
    flushLayout = false,
  ) => {
    if (!Number.isFinite(nextHeight) || nextHeight <= 0) {
      return;
    }

    const roundedHeight = Math.round(nextHeight);
    const currentPageIdentity = currentPageIdentityRef.current[pageKey];
    if (!currentPageIdentity) {
      // A disconnected ResizeObserver callback from a replaced page must not
      // reintroduce its height under a key now owned by different content.
      return;
    }
    // Provenance is recomputed on every measurement, equal height included:
    // placeholder activation can change it without changing geometry.
    const previousIdentity = measuredPageIdentityRef.current[pageKey];
    const fullyRenderedMessageIds = pageNode
      ? collectFullyRenderedMessageIds(
          pageNode,
          previousIdentity?.fullyRenderedMessageIds,
        )
      : undefined;
    const measuredIdentity: PageMeasurementIdentity =
      previousIdentity !== undefined &&
      previousIdentity.messages === currentPageIdentity.messages &&
      previousIdentity.hasTrailingGap === currentPageIdentity.hasTrailingGap &&
      previousIdentity.fullyRenderedMessageIds === fullyRenderedMessageIds
        ? previousIdentity
        : { ...currentPageIdentity, fullyRenderedMessageIds };
    const previousHeight = pageHeightsRef.current[pageKey];
    const node = scrollContainerRef.current;
    const pending = pendingDeferredLayoutAnchorRef?.current;
    const currentPending = isActiveRef.current && pending && pending.isCurrent?.() !== false;
    const pendingSlot = currentPending
      ? findMountedMessageSlotById(pageNode ?? null, pending.messageId)
      : null;
    // A later layout commit can be a paint too late when the shortened
    // message has already disappeared behind the top of the viewport.
    if (
      node && pending && pendingSlot && isDetachedFromBottomRef.current &&
      !isMessagePrependCommitRef.current && messageAnchorPointWasRemoved(pendingSlot, pending)
    ) {
      const lastTop = peekMessageStackVirtualizerPositionCorrection(node) ?? lastNativeScrollTopRef.current;
      if (!movedFromReaderPosition(node, lastTop)) {
        notifyMessageStackReaderLanding(node, pending, "removed");
      }
    }
    if (previousHeight !== undefined && Math.abs(previousHeight - roundedHeight) < 1) {
      measuredPageIdentityRef.current[pageKey] = measuredIdentity;
      // Offsetting slot resizes can move the reader without changing the
      // page total. Correct before paint, even while the image is loading.
      const reader = pending ?? latestVisibleMessageAnchorRef.current;
      // The measuring page can precede the page that owns the anchor.
      const stillPending = currentPending && pendingDeferredLayoutAnchorRef?.current === pending;
      if (pageNode && isDetachedFromBottomRef.current && (!pending || stillPending) &&
          reader && !reader.predictedFromWheel) {
        correctDetachedAnchor(node, pageIndex, 0, reader);
      }
      // The layout effect still owns completion of the scoped request.
      if (pendingSlot) bumpLayoutVersion();
      return;
    }

    const previousLayoutHeight =
      previousHeight ?? layoutPageHeightsRef.current[pageKey];
    const layoutHeightDelta =
      previousLayoutHeight !== undefined &&
      Number.isFinite(previousLayoutHeight)
        ? roundedHeight - previousLayoutHeight
        : 0;
    pageHeightsRef.current[pageKey] = roundedHeight;
    measuredPageIdentityRef.current[pageKey] = measuredIdentity;
    layoutPageHeightsRef.current[pageKey] = roundedHeight;

    if (node && hasUserScrollInteractionRef.current && !isScrollContainerNearBottom(node)) {
      shouldKeepBottomAfterLayoutRef.current = false;
    }
    const isCurrentlyActive = isActiveRef.current;
    const shouldKeepBottom =
      isCurrentlyActive && node
        ? !isDetachedFromBottomRef.current &&
          (shouldKeepBottomAfterLayoutRef.current || isScrollContainerNearBottom(node))
        : false;
    if (shouldKeepBottom) {
      shouldKeepBottomAfterLayoutRef.current = true;
    } else {
      clearPendingDeferredBottomRestore();
    }

    const isInUserScrollCooldown = () =>
      performance.now() - lastUserScrollInputTimeRef.current <
      userScrollAdjustmentCooldownMs;

    const restoreBottomAfterLayout = () => {
      if (
        !node ||
        !shouldKeepBottom ||
        hasUserScrollInteractionRef.current ||
        isInUserScrollCooldown()
      ) {
        return;
      }
      window.requestAnimationFrame(() => {
        if (scrollContainerRef.current !== node) {
          return;
        }
        if (
          hasUserScrollInteractionRef.current ||
          isDetachedFromBottomRef.current ||
          !shouldKeepBottomAfterLayoutRef.current ||
          isInUserScrollCooldown()
        ) {
          return;
        }
        if (!requestMessageStackBottomRepin(node)) {
          const target = Math.max(node.scrollHeight - node.clientHeight, 0);
          writeScrollTopAndSyncViewport(node, target);
        }
      });
    };

    const latestVisiblePageRange = visiblePageRangeRef.current;
    correctDetachedAnchor(node, pageIndex, layoutHeightDelta);
    const isVisiblePage =
      pageIndex >= latestVisiblePageRange.startIndex &&
      pageIndex < latestVisiblePageRange.endIndex;
    const intersectsViewport =
      node !== null && doesMountedPageIntersectViewport(node, pageNode);
    if (isVisiblePage || intersectsViewport) {
      clearPendingDeferredLayoutTimer();
      if (
        shouldFlushVirtualizedPageHeightLayout({
          flushLayout,
          hasUserScrollInteraction: hasUserScrollInteractionRef.current,
          isInUserScrollCooldown: isInUserScrollCooldown(),
          shouldKeepBottom,
        })
      ) {
        // ResizeObserver measurements arrive in an animation frame before
        // paint. Commit the refined spacer synchronously only when its paired
        // bottom restoration can run in the same frame. During the user-scroll
        // cooldown both parts stay asynchronous so inertial input keeps
        // authority over the viewport.
        flushSync(bumpLayoutVersion);
      } else {
        bumpLayoutVersion();
      }
      if (
        shouldKeepBottom &&
        !hasUserScrollInteractionRef.current &&
        isInUserScrollCooldown()
      ) {
        const remainingCooldown =
          userScrollAdjustmentCooldownMs -
          (performance.now() - lastUserScrollInputTimeRef.current);
        // Re-run the layout-owned bottom restoration once the gesture window
        // expires. This avoids both a permanent post-measurement gap and a
        // synchronous recapture between inertial native scroll ticks.
        scheduleDeferredBottomRestoreLayoutVersion(remainingCooldown);
        return;
      }
      clearPendingDeferredBottomRestore();
      restoreBottomAfterLayout();
      return;
    }

    const timeSinceUserScroll = performance.now() - lastUserScrollInputTimeRef.current;
    const inUserScrollCooldown = timeSinceUserScroll < userScrollAdjustmentCooldownMs;
    if (inUserScrollCooldown) {
      const remainingCooldown =
        userScrollAdjustmentCooldownMs - timeSinceUserScroll;
      if (shouldKeepBottom && !hasUserScrollInteractionRef.current) {
        scheduleDeferredBottomRestoreLayoutVersion(remainingCooldown);
      } else {
        scheduleDeferredLayoutVersion(remainingCooldown);
      }
      return;
    }

    scheduleDeferredLayoutVersion(0);
    restoreBottomAfterLayout();
  };

  return useStableEvent(handlePageHeightChange);
}
