// Owns virtualized conversation page segmentation, page-height estimation,
// and DOM measurement helpers.
// Does not own React state, mounted-range scheduling, or message rendering.
// Split from: ui/src/panels/VirtualizedConversationMessageList.tsx.
import { isExpandedPromptOpen } from "../ExpandedPromptPanel";
import {
  ANCHOR_TOLERANCE_PX,
  messageStackNativeScrollOwnershipMovesTowardBottom,
  peekMessageStackNativeScrollOwnership,
  type MeasuredReaderMovement,
} from "../message-stack-scroll-sync";
import type { Message } from "../types";
import type { DeferredViewportAnchor } from "./virtualized-conversation-types";
import {
  DEFAULT_VIRTUALIZED_VIEWPORT_HEIGHT,
  isScrollContainerAtPhysicalBottom,
  VIRTUALIZED_MESSAGE_GAP_PX,
} from "./conversation-virtualization";

export const VIRTUALIZED_MESSAGES_PER_PAGE = 8;
const MIN_PAGE_COVERAGE_HEIGHT_PX = 64;

export type VirtualizedRange = { startIndex: number; endIndex: number };

export type MessageLocation = {
  message: Message;
  messageIndex: number;
  pageIndex: number;
  pageLocalIndex: number;
};

export type VisibleMessageAnchor = {
  messageId: string;
  viewportOffsetPx: number;
  // Geometry and pointer ownership can both change before native delivery.
  // This observation belongs only to the movement that exposed this point.
  unreportedScroll?: MeasuredReaderMovement;
  predictedFromWheel?: true;
};

export type AnchorScrollWriter = (
  node: HTMLElement,
  top: number,
  options?: { intent: "anchor"; preservedAnchor?: VisibleMessageAnchor | null },
) => void;

export type PendingVisibleMessageAnchor = VisibleMessageAnchor & {
  remainingAttempts: number;
  userScrollGeneration: number;
  // If navigation beat scroll delivery, compensate the slot displacement
  // when it remounts. Its previous message offset is no longer the target.
  movedReader?: { slotTop: number; origin: number; arrivalTop: number | undefined };
  // Set while a history prepend's compensation is still unapplied: the
  // estimated scrollTop delta that keeps the viewport on its content when the
  // exact anchor restore cannot run.
  fallbackScrollDeltaPx?: number;
};

export type MessagePage = {
  key: string;
  pageIndex: number;
  startIndex: number;
  endIndex: number;
  hasTrailingGap: boolean;
  messages: Message[];
};

export type EstimatedPageHeightEntry = {
  cacheKey: string;
  height: number;
  identity: PageMeasurementIdentity;
};

export type PageMeasurementIdentity = {
  hasTrailingGap: boolean;
  messages: readonly Message[];
  // DOM measurement provenance, not wire-content identity. A placeholder's
  // height is useful geometry, but is not proof its heavy content was rendered.
  fullyRenderedMessageIds?: readonly string[];
};

// Hydration can replace a message object without changing anything rendered.
// Reference identity is the fast path, not evidence that a measured page has
// changed. Compare all wire fields on replacement so attachments, command
// state, and future message variants cannot silently reuse stale geometry.
// Compare values directly rather than serializing large transcripts twice.
function sameMeasurementContent(previous: unknown, next: unknown): boolean {
  if (previous === next) return true;
  if (
    previous === null || next === null ||
    typeof previous !== "object" || typeof next !== "object"
  ) return false;
  if (Array.isArray(previous)) {
    return (
      Array.isArray(next) && previous.length === next.length &&
      previous.every((value, index) => sameMeasurementContent(value, next[index]))
    );
  }
  if (Array.isArray(next)) return false;
  const before = previous as Record<string, unknown>;
  const after = next as Record<string, unknown>;
  const keys = Object.keys(before);
  return (
    keys.length === Object.keys(after).length && keys.every((key) =>
      Object.prototype.hasOwnProperty.call(after, key) &&
      sameMeasurementContent(before[key], after[key]))
  );
}

export function pageMatchesMeasurement(
  page: MessagePage,
  identity: PageMeasurementIdentity | undefined,
) {
  return (
    identity !== undefined &&
    page.hasTrailingGap === identity.hasTrailingGap &&
    page.messages.length === identity.messages.length &&
    page.messages.every(
      (message, index) => sameMeasurementContent(message, identity.messages[index]),
    )
  );
}

export function pagePreservesMountedMeasurement(
  page: MessagePage,
  identity: PageMeasurementIdentity | undefined,
) {
  return (
    identity !== undefined &&
    identity.messages.length <= page.messages.length &&
    identity.messages.every(
      (message, index) =>
        message.id === page.messages[index]?.id &&
        message.type === page.messages[index]?.type,
    )
  );
}

export function buildMessagePages(
  messages: Message[],
  messageStartIndex = 0,
) {
  const pages: MessagePage[] = [];
  for (let startIndex = 0; startIndex < messages.length; ) {
    const globalStartIndex = messageStartIndex + startIndex;
    const remainingInGlobalPage =
      VIRTUALIZED_MESSAGES_PER_PAGE -
      (globalStartIndex % VIRTUALIZED_MESSAGES_PER_PAGE);
    const endIndex = Math.min(
      startIndex + remainingInGlobalPage,
      messages.length,
    );
    const pageMessages = messages.slice(startIndex, endIndex);
    const firstMessageId = pageMessages[0]?.id ?? `page-${startIndex}`;
    pages.push({
      // Appending within a band must not remount its existing cards. Window
      // shifts still replace a partial first band; message identity checks,
      // not this DOM key, decide whether an old measurement remains usable.
      key: `${globalStartIndex}:${firstMessageId}`,
      pageIndex: pages.length,
      startIndex,
      endIndex,
      hasTrailingGap: endIndex < messages.length,
      messages: pageMessages,
    });
    startIndex = endIndex;
  }
  return pages;
}

export function findPageIndexContainingMessage(
  pages: readonly MessagePage[],
  messageIndex: number,
) {
  if (!Number.isInteger(messageIndex) || messageIndex < 0) {
    return -1;
  }
  return pages.findIndex(
    (page) => messageIndex >= page.startIndex && messageIndex < page.endIndex,
  );
}

export function findPageIndexContainingMessageBoundary(
  pages: readonly MessagePage[],
  messageBoundaryIndex: number,
) {
  if (!Number.isInteger(messageBoundaryIndex) || messageBoundaryIndex <= 0) {
    return -1;
  }
  return pages.findIndex(
    (page) =>
      messageBoundaryIndex > page.startIndex &&
      messageBoundaryIndex <= page.endIndex,
  );
}

export function buildPageLayout(pageHeights: number[]) {
  const tops = new Array<number>(pageHeights.length);
  let totalHeight = 0;
  for (let index = 0; index < pageHeights.length; index += 1) {
    tops[index] = totalHeight;
    totalHeight += pageHeights[index] ?? 0;
  }
  return { tops, totalHeight };
}

export function resolveRenderedPageCoverageHeight(pageNodes: HTMLElement[]) {
  let minHeight = Number.POSITIVE_INFINITY;
  for (const pageNode of pageNodes) {
    const height = pageNode.getBoundingClientRect().height;
    if (Number.isFinite(height) && height > 0) {
      minHeight = Math.min(minHeight, height);
    }
  }

  return Number.isFinite(minHeight)
    ? Math.max(minHeight, MIN_PAGE_COVERAGE_HEIGHT_PX)
    : null;
}

export function resolvePageCoverageHeight(
  pageHeights: number[],
  pageIndex: number,
  renderedCoverageHeight: number | null,
) {
  const measuredOrEstimatedHeight = pageHeights[pageIndex];
  const fallbackHeight =
    Number.isFinite(measuredOrEstimatedHeight) && measuredOrEstimatedHeight > 0
      ? measuredOrEstimatedHeight
      : DEFAULT_VIRTUALIZED_VIEWPORT_HEIGHT;
  const coverageHeight =
    renderedCoverageHeight !== null
      ? Math.min(fallbackHeight, renderedCoverageHeight)
      : fallbackHeight;
  return Math.max(coverageHeight, MIN_PAGE_COVERAGE_HEIGHT_PX);
}

function getMountedMessageSlots(virtualizedListRoot: ParentNode | null) {
  if (!virtualizedListRoot) {
    return [];
  }
  return Array.from(
    virtualizedListRoot.querySelectorAll<HTMLElement>(
      ".virtualized-message-slot[data-message-id], .message-slot[data-message-id]",
    ),
  );
}

export function findMountedMessageSlotById(
  virtualizedListRoot: ParentNode | null,
  messageId: string,
) {
  return (
    getMountedMessageSlots(virtualizedListRoot).find(
      (slot) => slot.dataset.messageId === messageId,
    ) ?? null
  );
}

export function captureFirstVisibleMountedMessageAnchor(
  virtualizedListRoot: ParentNode | null,
  scrollContainerNode: HTMLElement,
  previousTop?: number,
  observed?: VisibleMessageAnchor["unreportedScroll"],
): VisibleMessageAnchor | null {
  const containerRect = scrollContainerNode.getBoundingClientRect();
  for (const slot of getMountedMessageSlots(virtualizedListRoot)) {
    const rect = slot.getBoundingClientRect();
    if (rect.bottom <= containerRect.top || rect.top >= containerRect.bottom) {
      continue;
    }
    if (!slot.dataset.messageId) {
      return null;
    }
    const anchor: VisibleMessageAnchor = {
      messageId: slot.dataset.messageId,
      viewportOffsetPx: rect.top - containerRect.top,
    };
    // Wheel prewarm or a layout commit may expose a new reader before
    // native scroll delivery. A prepend needs the position measured now,
    // not this offset combined with the previous scrollTop.
    const movement = matchingReaderMovement(scrollContainerNode, observed);
    const origin = observed?.top ?? previousTop;
    if (movement) {
      anchor.unreportedScroll = movement;
    } else if (origin !== undefined && movedFromReaderPosition(scrollContainerNode, origin)) {
      anchor.unreportedScroll = {
        anchor: { messageId: anchor.messageId, viewportOffsetPx: anchor.viewportOffsetPx },
        top: scrollContainerNode.scrollTop,
        deltaPx: scrollContainerNode.scrollTop - origin,
        ownedArrival: isOwnedReaderArrival(scrollContainerNode),
      };
    }
    return anchor;
  }
  return null;
}

export const DEFERRED_CONTENT_PENDING_SELECTOR = '[data-deferred-content-pending="true"]';

export function isAnchorImage(target: EventTarget | null, anchor: VisibleMessageAnchor) {
  return target instanceof HTMLImageElement &&
    target.closest<HTMLElement>("[data-message-id]")?.dataset.messageId === anchor.messageId;
}

function messageContentPending(slot: HTMLElement, pointY?: number) {
  for (const item of slot.querySelectorAll(`${DEFERRED_CONTENT_PENDING_SELECTOR}, img`)) {
    if (item instanceof HTMLImageElement && item.complete) continue;
    if (pointY === undefined || item.getBoundingClientRect().top <= pointY) return true;
  }
  return false;
}

// A placeholder can shrink again even after the point fits. Content below
// the point cannot move it and may stay deferred until the reader scrolls.
type MountedReaderOffset = Pick<VisibleMessageAnchor, "viewportOffsetPx">;

export function messageAnchorContentPending(slot: HTMLElement, anchor: MountedReaderOffset, slotTop: number) {
  return messageContentPending(slot, slotTop - anchor.viewportOffsetPx);
}

// Later messages can make the desired scrollTop reachable before this card
// contains the saved point. Keep the loading card in view until it grows.
export function reachableReaderOffset(
  slot: HTMLElement,
  offset: number,
  height: number,
  viewportHeight: number,
) {
  // Rounding scrollTop can hide the last fraction of a loading card.
  const room = height + offset;
  if (height > 0 && (room <= 0 || (room <= ANCHOR_TOLERANCE_PX && messageContentPending(slot)))) {
    return -Math.max(0, height - viewportHeight);
  }
  return offset;
}

// A prepend can move the slot before the virtual spacers have settled. Use
// the point available in the card, without capping the compensation at the
// provisional scrollHeight. Only a landing check needs the current DOM limit.
export function measureMountedAnchorTarget(
  node: HTMLElement,
  slot: HTMLElement,
  anchor: MountedReaderOffset,
) {
  const rect = slot.getBoundingClientRect();
  const current = rect.top - node.getBoundingClientRect().top;
  const offset = reachableReaderOffset(slot, anchor.viewportOffsetPx, rect.height, node.clientHeight);
  return {
    rect, current, requestedTop: Math.max(node.scrollTop + current - offset, 0),
    limitedByCard: offset !== anchor.viewportOffsetPx,
  };
}

export function measureMountedAnchorRestore(
  node: HTMLElement,
  slot: HTMLElement,
  anchor: MountedReaderOffset,
) {
  const { rect, current, requestedTop, limitedByCard } = measureMountedAnchorTarget(node, slot, anchor);
  const remaining = current - anchor.viewportOffsetPx;
  const containsPoint = rect.height > 0 && rect.height + anchor.viewportOffsetPx > 0;
  // Rounded heights can understate the reachable end. Let the browser
  // clamp the request, but don't repeat a write at the physical limit.
  const targetTop = requestedTop > node.scrollTop && atReaderScrollLimit(node)
    ? node.scrollTop : requestedTop;
  const restored = containsPoint && Math.abs(remaining) <= ANCHOR_TOLERANCE_PX &&
    !messageAnchorContentPending(slot, anchor, rect.top);
  return { remaining, restored, targetTop, limitedByCard, slotTop: node.scrollTop + current };
}

// A collapsed card can remove the point itself. Zero height is unmeasured,
// and deferred content or an image may still expand the remounted message.
export function messageAnchorPointWasRemoved(
  slot: HTMLElement,
  anchor: VisibleMessageAnchor,
  height = slot.getBoundingClientRect().height,
) {
  if (!(height > 0 && height + anchor.viewportOffsetPx <= 0)) return false;
  return !messageContentPending(slot);
}

export function mountedReaderPoint(
  root: ParentNode | null,
  anchor: VisibleMessageAnchor,
) {
  const slot = findMountedMessageSlotById(root, anchor.messageId);
  if (!slot) return null;
  return messageAnchorPointWasRemoved(slot, anchor) ? "removed" : "available";
}

// scrollHeight and clientHeight round independently. Check the rendered
// end of the stack in the ambiguous range so rounding at fractional zoom
// doesn't hide a deliberate small move away from the bottom.
export function atReaderScrollLimit(node: HTMLElement) {
  const gap = Math.max(0, node.scrollHeight - node.clientHeight) - node.scrollTop;
  if (Math.abs(gap) > 1) return false;
  const last = node.lastElementChild;
  if (!last) return Math.abs(gap) <= ANCHOR_TOLERANCE_PX;
  const padding = Number.parseFloat(getComputedStyle(node).paddingBottom) || 0;
  // Chrome snaps the viewport and content extents separately to device
  // pixels. Compare them from the same origin before subtracting.
  const viewport = node.getBoundingClientRect();
  const end = last.getBoundingClientRect().bottom + padding - viewport.top;
  const scale = window.devicePixelRatio || 1;
  return Math.round(end * scale) <= Math.round(viewport.height * scale);
}

// Every frame of a drag uses the same rendered end as the initial escape.
// Wheel and key steps keep their existing bottom tolerance.
export function isOwnedReaderArrival(node: HTMLElement, ownership = peekMessageStackNativeScrollOwnership(node)) {
  return messageStackNativeScrollOwnershipMovesTowardBottom(ownership) &&
    (ownership?.owner === "pointer" || ownership?.owner === "touch"
      ? atReaderScrollLimit(node)
      : isScrollContainerAtPhysicalBottom(node));
}

// A passive clamp only moves back from a position the stack can no longer
// contain. A reader moving away from an already measured limit wins.
export function movedFromReaderPosition(node: HTMLElement, top: number | undefined) {
  // Compare actual browser landings exactly. The geometry tolerance would
  // swallow a whole device pixel of reader movement at 2x scaling.
  if (top === undefined || node.scrollTop === top) return false;
  return node.scrollTop > top || !atReaderScrollLimit(node);
}

// The browser can clamp the observed top while the scroll event is queued.
// Keep its original end verdict until a different reader movement takes over.
export function matchingReaderMovement(node: HTMLElement, movement: VisibleMessageAnchor["unreportedScroll"]) {
  return movement && !movedFromReaderPosition(node, movement.top) ? movement : undefined;
}

// Keep the scoped request's identity and callbacks. A prepend can arrive
// before the next layout effect, so remember where the slot is now, even
// when the point inside it is still out of reach.
export function retainMeasuredReaderAnchor(
  pending: DeferredViewportAnchor | null,
  anchor: VisibleMessageAnchor,
  slotTop: number,
): DeferredViewportAnchor {
  if (!pending) return { ...anchor, unreportedScroll: undefined, measuredSlotTop: slotTop };
  if (pending.messageId === anchor.messageId) pending.measuredSlotTop = slotTop;
  return pending;
}

// Shrinking content above the reader can clamp the old scrollTop even
// when the same message offset now fits higher up. Keep the identity until
// measurement can correct it, just as for a temporarily unreachable point.
export function classifyMountedMessageAnchorClamp(
  root: ParentNode | null,
  node: HTMLElement,
  anchor: VisibleMessageAnchor | null | undefined,
  previousTop: number,
): { kind: "clamped"; anchor: VisibleMessageAnchor; slotTop: number } | { kind: "removed" } | null {
  // A wheel prewarm can change the limit before the native wheel step.
  // Its predicted offset already includes that step and must not be replayed.
  if (!anchor || anchor.predictedFromWheel || node.scrollTop > previousTop ||
      !atReaderScrollLimit(node)) return null;
  const slot = findMountedMessageSlotById(root, anchor.messageId);
  if (!slot) return null;
  const rect = slot.getBoundingClientRect();
  if (messageAnchorPointWasRemoved(slot, anchor, rect.height)) {
    return { kind: "removed" };
  }
  const slotTop = node.scrollTop + rect.top - node.getBoundingClientRect().top;
  const anchorTop = slotTop - anchor.viewportOffsetPx;
  return previousTop > node.scrollTop || anchorTop > node.scrollTop + ANCHOR_TOLERANCE_PX
    ? { kind: "clamped", anchor, slotTop } : null;
}

export function doesMountedPageIntersectViewport(
  scrollContainerNode: HTMLElement,
  pageNode: HTMLElement | null | undefined,
) {
  if (!pageNode) {
    return false;
  }
  const containerRect = scrollContainerNode.getBoundingClientRect();
  const pageRect = pageNode.getBoundingClientRect();
  return pageRect.bottom > containerRect.top && pageRect.top < containerRect.bottom;
}

export function estimatePageHeight(
  page: MessagePage,
  estimateMessageHeight: (message: Message) => number,
) {
  if (page.messages.length === 0) {
    return 0;
  }

  let total = 0;
  for (let index = 0; index < page.messages.length; index += 1) {
    total += estimateMessageHeight(page.messages[index]!);
    if (index < page.messages.length - 1) {
      total += VIRTUALIZED_MESSAGE_GAP_PX;
    }
  }
  if (page.hasTrailingGap) {
    total += VIRTUALIZED_MESSAGE_GAP_PX;
  }
  return total;
}

export function buildPageEstimateCacheKey(
  page: MessagePage,
  availableWidthPx: number,
) {
  const widthBucket = resolveEstimateWidthBucket(availableWidthPx);
  const expandedPromptKey = page.messages
    .flatMap((message) =>
      message.type === "text" &&
      message.author === "you" &&
      message.expandedText &&
      isExpandedPromptOpen(message.id)
        ? [message.id]
        : [],
    )
    .join(",");
  return `${page.key}:${widthBucket}:${expandedPromptKey}`;
}

function resolveEstimateWidthBucket(availableWidthPx: number) {
  return Number.isFinite(availableWidthPx) && availableWidthPx > 0
    ? Math.round(availableWidthPx)
    : 0;
}

export function estimateMessageOffsetWithinPage(
  page: MessagePage,
  messageLocalIndex: number,
  estimateMessageHeight: (message: Message) => number,
) {
  if (
    !Number.isInteger(messageLocalIndex) ||
    messageLocalIndex < 0 ||
    messageLocalIndex > page.messages.length
  ) {
    return null;
  }

  let offset = 0;
  for (let index = 0; index < messageLocalIndex; index += 1) {
    offset += estimateMessageHeight(page.messages[index]!);
    offset += VIRTUALIZED_MESSAGE_GAP_PX;
  }
  return offset;
}
