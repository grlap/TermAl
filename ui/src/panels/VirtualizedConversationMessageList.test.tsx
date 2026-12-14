import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { useLayoutEffect, type ReactNode, type RefObject } from "react";
import { flushSync } from "react-dom";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  VIRTUALIZED_USER_SCROLL_ADJUSTMENT_COOLDOWN_MS,
  resolvePrependedMessageCount,
  resolveVirtualizedScrollWriteTarget,
} from "./virtualized-conversation-controller";
import {
  VirtualizedConversationMessageList,
  retainLatestVisibleMessageAnchor,
} from "./VirtualizedConversationMessageList";
import {
  resolveBottomReentryScrollKind,
  resolveNativeScrollKind,
} from "./virtualized-conversation-scroll-events";
import { type VirtualizedConversationMessageListHandleRef } from "./virtualized-conversation-types";
import {
  VIRTUALIZED_MESSAGE_GAP_PX,
  buildVirtualizedMessageLayout,
  estimateConversationMessageHeight,
  resolveEstimatedConversationMessageHeight,
  type EstimatedMessageHeightEntry,
} from "./conversation-virtualization";
import {
  DEFERRED_RENDER_RESUME_EVENT,
  DEFERRED_RENDER_SUSPENDED_ATTRIBUTE,
} from "../deferred-render";
import {
  MESSAGE_STACK_BOTTOM_FOLLOW_SCROLL_MS,
  MESSAGE_STACK_BOTTOM_REPIN_REQUEST_EVENT,
  MESSAGE_STACK_KEYBOARD_OWNERSHIP_MS,
  MESSAGE_STACK_NAVIGATION_START_EVENT,
  MESSAGE_STACK_READER_LANDING_EVENT,
  MESSAGE_STACK_SCROLL_WRITE_EVENT,
  MESSAGE_STACK_USER_SCROLL_INTENT_EVENT,
  claimMessageStackNativeScrollOwnership,
  consumeMessageStackVirtualizerPositionCorrection,
  markMessageStackWheelEventSuppressed,
  notifyMessageStackScrollWrite,
  notifyMessageStackUserScrollIntent,
  peekMessageStackNativeScrollOwnership,
} from "../message-stack-scroll-sync";
import { mountedPrependRestoreIsCurrent } from "./virtualized-conversation-mounted-range";
import { useConversationHistoryScroll } from "./useConversationHistoryScroll";
import {
  SESSION_HISTORY_PAGE_MESSAGE_COUNT,
  SESSION_TAIL_WINDOW_MESSAGE_COUNT,
} from "../session-tail-policy";
import type { Message } from "../types";
import { DeferredHeavyContent } from "../deferred-heavy-content";
import { DeferredHeavyContentActivationProvider } from "../deferred-heavy-content-activation";

function makeTextMessages(count: number): Message[] {
  return Array.from({ length: count }, (_, index) => ({
    id: `message-${index + 1}`,
    type: "text",
    timestamp: `10:${String(index).padStart(2, "0")}`,
    author: index % 2 === 0 ? "you" : "assistant",
    text: `Message ${index + 1}`,
  }));
}

describe("virtualized scroll write authority", () => {
  it("discards a stale requested target after bottom-follow becomes authoritative", () => {
    expect(
      resolveVirtualizedScrollWriteTarget({
        hasUserScrollInteraction: false,
        isDetachedFromBottom: false,
        realDomBottom: 52_788,
        requestedScrollTop: 51_966,
        shouldKeepBottom: true,
      }),
    ).toBe(52_788);

    expect(
      resolveVirtualizedScrollWriteTarget({
        hasUserScrollInteraction: true,
        isDetachedFromBottom: true,
        realDomBottom: 52_788,
        requestedScrollTop: 51_966,
        shouldKeepBottom: false,
      }),
    ).toBe(51_966);
  });

  it("retains the last measurable anchor through a spacer-only frame", () => {
    const current = {
      messageId: "message-4",
      viewportOffsetPx: 32,
    };
    expect(retainLatestVisibleMessageAnchor(current, null)).toBe(current);
    expect(
      retainLatestVisibleMessageAnchor(current, {
        messageId: "message-5",
        viewportOffsetPx: 48,
      }),
    ).toEqual({ messageId: "message-5", viewportOffsetPx: 48 });
  });
});

function makeDomRect({
  top = 0,
  height = 0,
  width = 100,
}: {
  top?: number;
  height?: number;
  width?: number;
}) {
  return {
    bottom: top + height,
    height,
    left: 0,
    right: width,
    top,
    width,
    x: 0,
    y: top,
    toJSON: () => ({}),
  } as DOMRect;
}

type VirtualizedHarnessOptions = {
  clientHeight?: number;
  clientWidth?: number;
  initialScrollTop?: number;
  messageStartIndex?: number;
  messages: Message[];
  renderMessageCard?: (
    message: Message,
    preferImmediateHeavyRender: boolean,
  ) => JSX.Element;
  conversationSearchQuery?: string;
  conversationSearchMatchedItemKeys?: ReadonlySet<string>;
  conversationSearchActiveItemKey?: string | null;
  preferInitialEstimatedBottomViewport?: boolean;
  scrollHeight?: () => number;
  slotRect?: (
    message: Message,
    messageIndex: number,
    scrollTop: number,
  ) => { height: number; top: number } | null;
  slotHeight?: (message: Message) => number;
  tailFollowIntent?: boolean;
  tailFollowIntentIsAuthoritative?: boolean;
  committedDomGeometry?: boolean;
  includeHistoryExtent?: boolean;
  committedSlotHeight?: (slot: HTMLElement) => number;
  manualAnimationFrames?: boolean;
  modelPaneActivation?: boolean;
  onBeforeActivationRestore?: (node: HTMLElement) => void;
  virtualizerHandleRef?: VirtualizedConversationMessageListHandleRef;
};

type VirtualizedSearchOptions = Pick<
  VirtualizedHarnessOptions,
  | "conversationSearchActiveItemKey"
  | "conversationSearchMatchedItemKeys"
  | "conversationSearchQuery"
>;

function createConversationFrameScheduler(manual: boolean) {
  let nextFrameId = 1;
  const cancelledFrameIds = new Set<number>();
  const pendingFrames = new Map<number, FrameRequestCallback>();
  return {
    cancelledFrameIds,
    pendingFrames,
    requestAnimationFrame: (callback: FrameRequestCallback) => {
      const frameId = nextFrameId++;
      if (manual) {
        pendingFrames.set(frameId, callback);
      } else {
        queueMicrotask(() => {
          if (!cancelledFrameIds.has(frameId)) callback(performance.now());
        });
      }
      return frameId;
    },
    cancelAnimationFrame: vi.fn((frameId: number) => {
      cancelledFrameIds.add(frameId);
      pendingFrames.delete(frameId);
    }),
  };
}

function renderVirtualizedHarness({
  clientHeight: initialClientHeight = 500,
  clientWidth = 1000,
  initialScrollTop = 0,
  messageStartIndex = 0,
  messages,
  renderMessageCard = (message) => (
    <article className="message-card">{message.id}</article>
  ),
  conversationSearchQuery = "",
  conversationSearchMatchedItemKeys = new Set(),
  conversationSearchActiveItemKey = null,
  preferInitialEstimatedBottomViewport = false,
  scrollHeight,
  slotRect,
  slotHeight = () => 80,
  tailFollowIntent = false,
  tailFollowIntentIsAuthoritative = false,
  committedDomGeometry = false,
  includeHistoryExtent = false,
  committedSlotHeight,
  manualAnimationFrames = false,
  modelPaneActivation = false,
  onBeforeActivationRestore,
  virtualizerHandleRef,
}: VirtualizedHarnessOptions) {
  let clientHeight = initialClientHeight;
  const OriginalResizeObserver = window.ResizeObserver;
  const originalRequestAnimationFrame = window.requestAnimationFrame;
  const originalCancelAnimationFrame = window.cancelAnimationFrame;
  const originalGetBoundingClientRect = Element.prototype.getBoundingClientRect;
  const resizeCallbacks = new Map<Element, ResizeObserverCallback>();
  const frameScheduler = createConversationFrameScheduler(manualAnimationFrames);
  const { cancelledFrameIds, pendingFrames } = frameScheduler;
  let resizeObserveCount = 0;
  let scrollTop = initialScrollTop;
  const scrollWrites: number[] = [];
  const buildEstimatedLayout = (nextMessages: Message[]) =>
    buildVirtualizedMessageLayout(
      nextMessages.map((message) =>
        estimateConversationMessageHeight(message, {
          availableWidthPx: clientWidth,
        }),
      ),
  );
  let currentMessages = messages;
  let currentMessageStartIndex = messageStartIndex;
  let currentSessionId = "session-a";
  let isActive = true;
  let estimatedLayout = buildEstimatedLayout(currentMessages);
  const nativeClamps: { before: number; after: number; height: number; keys: string[] }[] = [];
  let geometryObserver: MutationObserver | null = null;
  let geometryCache: ReturnType<typeof calculateCommittedGeometry> | null = null;
  // Read the committed spacer styles and mounted cards, not the virtualizer's
  // estimates. A real browser clamps scrollTop when this extent contracts,
  // even if application code never writes an upward position.
  const calculateCommittedGeometry = () => {
    const list = scrollNode.querySelector<HTMLElement>(".virtualized-message-list");
    const slots = new Map<HTMLElement, { top: number; height: number }>();
    const bands = new Map<HTMLElement, { top: number; height: number }>();
    const keys: string[] = [];
    const spacers: number[] = [];
    let height = 0;
    for (const child of Array.from(list?.children ?? [])) {
      const element = child as HTMLElement;
      if (element.classList.contains("virtualized-message-spacer")) {
        const spacer = Number.parseFloat(element.style.height) || 0;
        height += spacer;
        spacers.push(spacer);
      } else if (element.classList.contains("virtualized-message-page")) {
        const top = height;
        keys.push(element.dataset.pageKey ?? "");
        const pageSlots = Array.from(element.querySelectorAll<HTMLElement>(".virtualized-message-slot"));
        pageSlots.forEach((slot, index) => {
          const card = slot.querySelector<HTMLElement>("[data-fixture-height]");
          const slotExtent = committedSlotHeight?.(slot) ??
            (Number.parseFloat(card?.dataset.fixtureHeight ?? "0") || 0);
          slots.set(slot, { top: height, height: slotExtent });
          height += slotExtent;
          if (index + 1 < pageSlots.length) height += VIRTUALIZED_MESSAGE_GAP_PX;
        });
        const gap = element.querySelector<HTMLElement>(".virtualized-message-page-gap");
        height += Number.parseFloat(gap?.style.height ?? "0") || 0;
        bands.set(element, { top, height: height - top });
      }
    }
    if (list?.children.length === 0) {
      height = Number.parseFloat(list.style.height) || 0;
    }
    return { height: Math.max(clientHeight, height), slots, bands, keys, spacers };
  };
  const committedGeometry = () => {
    // The fixture models browser layout, which is reused until DOM geometry
    // changes. Re-scanning every slot for each rect/scroll read makes a single
    // scroll perform thousands of identical jsdom selector walks. takeRecords
    // observes mutations synchronously, including changes within layout effects.
    // Custom geometry callbacks may depend on external state, so never cache
    // them; the DOM-backed case depends only on nodes/attributes and viewport.
    if (!geometryObserver) return calculateCommittedGeometry();
    if (geometryObserver.takeRecords().length > 0) geometryCache = null;
    return geometryCache ??= calculateCommittedGeometry();
  };
  const readCommittedGeometry = () => {
    const geometry = committedGeometry();
    const clamped = Math.min(Math.max(scrollTop, 0), geometry.height - clientHeight);
    if (clamped !== scrollTop) {
      nativeClamps.push({ before: scrollTop, after: clamped, height: geometry.height, keys: geometry.keys });
      scrollTop = clamped;
    }
    return geometry;
  };
  const resolvedScrollHeight = committedDomGeometry
    ? () => readCommittedGeometry().height
    : scrollHeight ?? (() => estimatedLayout.totalHeight);

  const setCurrentMessages = (nextMessages: Message[]) => {
    currentMessages = nextMessages;
    estimatedLayout = buildEstimatedLayout(currentMessages);
  };
  const resolveMessageHeight = (message: Message | undefined) =>
    message ? slotHeight(message) : 80;
  const resolveMessageTop = (messageIndex: number) => {
    let top = 0;
    for (let index = 0; index < messageIndex; index += 1) {
      top += resolveMessageHeight(currentMessages[index]);
      if (index < currentMessages.length - 1) {
        top += VIRTUALIZED_MESSAGE_GAP_PX;
      }
    }
    return top - scrollTop;
  };
  const resolveMessageRangeHeight = (startIndex: number, endIndex: number) => {
    let height = 0;
    for (let index = startIndex; index < endIndex; index += 1) {
      height += resolveMessageHeight(currentMessages[index]);
      if (index < currentMessages.length - 1) {
        height += VIRTUALIZED_MESSAGE_GAP_PX;
      }
    }
    return height;
  };

  class ResizeObserverMock {
    private readonly targets = new Set<Element>();
    constructor(private readonly callback: ResizeObserverCallback) {}
    observe(target: Element) {
      resizeObserveCount += 1;
      resizeCallbacks.set(target, this.callback);
      this.targets.add(target);
    }
    disconnect() {
      if (committedDomGeometry) {
        for (const target of this.targets) resizeCallbacks.delete(target);
      }
      this.targets.clear();
    }
  }

  const scrollNode = document.createElement("div");
  if (committedDomGeometry && !committedSlotHeight) {
    geometryObserver = new MutationObserver(() => { geometryCache = null; });
    geometryObserver.observe(scrollNode, { childList: true, subtree: true, attributes: true });
  }
  Object.defineProperty(scrollNode, "clientHeight", {
    configurable: true,
    get: () => clientHeight,
  });
  Object.defineProperty(scrollNode, "clientWidth", {
    configurable: true,
    get: () => clientWidth,
  });
  Object.defineProperty(scrollNode, "scrollHeight", {
    configurable: true,
    get: resolvedScrollHeight,
  });
  Object.defineProperty(scrollNode, "scrollTop", {
    configurable: true,
    get: () => {
      if (committedDomGeometry) readCommittedGeometry();
      return scrollTop;
    },
    set: (nextValue: number) => {
      scrollTop = committedDomGeometry
        ? Math.min(Math.max(nextValue, 0), committedGeometry().height - clientHeight)
        : nextValue;
      scrollWrites.push(nextValue);
    },
  });

  window.ResizeObserver =
    ResizeObserverMock as unknown as typeof ResizeObserver;
  window.requestAnimationFrame = frameScheduler.requestAnimationFrame;
  window.cancelAnimationFrame = frameScheduler.cancelAnimationFrame;
  Element.prototype.getBoundingClientRect =
    function getBoundingClientRectMock() {
      const element = this as HTMLElement;
      if (committedDomGeometry) {
        const geometry = readCommittedGeometry();
        if (element.classList.contains("conversation-history-window")) {
          return makeDomRect({ height: geometry.height, top: -scrollTop, width: clientWidth });
        }
        const rect = geometry.slots.get(element) ?? geometry.bands.get(element);
        if (rect) {
          return makeDomRect({ ...rect, top: rect.top - scrollTop, width: clientWidth });
        }
      }
      if (element === scrollNode) {
        return makeDomRect({ height: clientHeight, width: clientWidth });
      }
      if (element.classList.contains("virtualized-message-page")) {
        const slots = element.querySelectorAll<HTMLElement>(".virtualized-message-slot");
        const startIndex = currentMessages.findIndex(
          (message) => message.id === slots[0]?.dataset.messageId,
        );
        const endIndex = startIndex + slots.length;
        if (
          Number.isFinite(startIndex) &&
          Number.isFinite(endIndex) &&
          startIndex >= 0 &&
          endIndex >= startIndex
        ) {
          return makeDomRect({
            height: resolveMessageRangeHeight(startIndex, endIndex),
            top: resolveMessageTop(startIndex),
            width: clientWidth,
          });
        }
      }
      if (element.classList.contains("virtualized-message-slot")) {
        const messageIndex = currentMessages.findIndex(
          (candidate) => candidate.id === element.dataset.messageId,
        );
        const message =
          messageIndex >= 0 ? currentMessages[messageIndex] : undefined;
        if (message) {
          const customRect = slotRect?.(message, messageIndex, scrollTop);
          if (customRect) {
            return makeDomRect(customRect);
          }
        }
        const height = resolveMessageHeight(message);
        return makeDomRect({
          top: messageIndex >= 0 ? resolveMessageTop(messageIndex) : 0,
          height,
        });
      }
      return makeDomRect({ height: clientHeight, width: clientWidth });
    };
  const scrollContainerRef = {
    current: scrollNode,
  } as RefObject<HTMLElement | null>;

  const renderList = (
    searchOptions: VirtualizedSearchOptions,
    history?: ReturnType<typeof useConversationHistoryScroll>,
  ) => (
    <VirtualizedConversationMessageList
      key={currentSessionId}
      isActive={isActive}
      renderMessageCard={committedDomGeometry
        ? (message, preferImmediateHeavyRender) => (
          <div data-fixture-height={slotHeight(message)}>
            {renderMessageCard(message, preferImmediateHeavyRender)}
          </div>
        )
        : renderMessageCard}
      sessionId={currentSessionId}
      messageStartIndex={currentMessageStartIndex}
      messages={currentMessages}
      scrollContainerRef={scrollContainerRef}
      tailFollowIntent={tailFollowIntent}
      tailFollowIntentIsAuthoritative={tailFollowIntentIsAuthoritative}
      onApprovalDecision={() => {}}
      onUserInputSubmit={async () => {}}
      onMcpElicitationSubmit={() => {}}
      onCodexAppRequestSubmit={() => {}}
      conversationSearchQuery={
        searchOptions.conversationSearchQuery ?? conversationSearchQuery
      }
      conversationSearchMatchedItemKeys={
        searchOptions.conversationSearchMatchedItemKeys ??
        conversationSearchMatchedItemKeys
      }
      conversationSearchActiveItemKey={
        "conversationSearchActiveItemKey" in searchOptions
          ? searchOptions.conversationSearchActiveItemKey
          : conversationSearchActiveItemKey
      }
      preferInitialEstimatedBottomViewport={
        preferInitialEstimatedBottomViewport
      }
      virtualizerHandleRef={history?.virtualizerHandleRef ?? virtualizerHandleRef}
      historyBeforePx={history?.prefixHeight}
      historyAfterPx={history?.suffixHeight}
      historyPrefixCorrectionPending={history?.prefixCorrectionPending}
    />
  );
  function HistoryWindow({ search }: { search: VirtualizedSearchOptions }) {
    const history = useConversationHistoryScroll({
      isActive, sessionId: currentSessionId, scrollStateKey: "pane",
      messageCount: currentMessageStartIndex + currentMessages.length,
      messageStartIndex: currentMessageStartIndex,
      renderedMessageCount: currentMessages.length,
      scrollContainerRef, virtualizerHandleRef, tailFollowIntent,
    });
    return (
      <div className="conversation-history-window" ref={history.contentRef}>
        {renderList(search, history)}
      </div>
    );
  }
  function ActivationRestore({ children, sessionId, active }: {
    children: ReactNode;
    sessionId: string;
    active: boolean;
  }) {
    useLayoutEffect(() => {
      if (!modelPaneActivation || !active) return;
      // The pane restores a saved FOLLOW tab after its child layout effects,
      // then requests the virtualized bottom again from its first frame.
      onBeforeActivationRestore?.(scrollNode);
      const pin = () => {
        if (!tailFollowIntent) return;
        scrollNode.scrollTop = Math.max(scrollNode.scrollHeight - clientHeight, 0);
        notifyMessageStackScrollWrite(scrollNode, { scrollKind: "bottom_pin" });
      };
      pin();
      const frame = window.requestAnimationFrame(pin);
      return () => window.cancelAnimationFrame(frame);
    }, [active, sessionId]);
    return children;
  }
  const renderView = (searchOptions: VirtualizedSearchOptions = {}) => (
    <ActivationRestore sessionId={currentSessionId} active={isActive}>
      {includeHistoryExtent ? <HistoryWindow search={searchOptions} /> : renderList(searchOptions)}
    </ActivationRestore>
  );
  if (committedDomGeometry) document.body.append(scrollNode);
  const result = render(renderView(), committedDomGeometry ? { container: scrollNode } : undefined);
  const restore = () => {
    // Effects must release their frames/observers while the owning harness is
    // still installed. Restoring jsdom globals first breaks manual-frame cleanup.
    result.unmount();
    geometryObserver?.disconnect();
    window.ResizeObserver = OriginalResizeObserver;
    window.requestAnimationFrame = originalRequestAnimationFrame;
    window.cancelAnimationFrame = originalCancelAnimationFrame;
    Element.prototype.getBoundingClientRect = originalGetBoundingClientRect;
    if (committedDomGeometry) scrollNode.remove();
  };

  return {
    ...result,
    get estimatedLayout() {
      return estimatedLayout;
    },
    get scrollTop() {
      return scrollTop;
    },
    get resizeObserveCount() {
      return resizeObserveCount;
    },
    resizeCallbacks,
    restore,
    scrollNode,
    scrollWrites,
    nativeClamps,
    capturePaint() {
      const geometry = readCommittedGeometry();
      return {
        scrollTop,
        height: geometry.height,
        bottomGap: geometry.height - clientHeight - scrollTop,
        keys: geometry.keys,
        spacers: geometry.spacers,
        visible: Array.from(geometry.slots, ([node, rect]) => ({
          node,
          id: node.dataset.messageId,
          top: rect.top - scrollTop,
          bottom: rect.top + rect.height - scrollTop,
        })).filter((slot) => slot.bottom > 0 && slot.top < clientHeight),
      };
    },
    advanceAnimationFrame() {
      const callbacks = Array.from(pendingFrames);
      pendingFrames.clear();
      act(() => {
        for (const [frameId, callback] of callbacks) {
          if (!cancelledFrameIds.has(frameId)) callback(performance.now());
        }
      });
    },
    takeLatestAnimationFrame() {
      const frames = Array.from(pendingFrames);
      const [frameId, callback] = frames[frames.length - 1]!;
      pendingFrames.delete(frameId);
      return () => act(() => callback(performance.now()));
    },
    rerenderWithSession(nextSessionId: string, nextMessages: Message[]) {
      currentSessionId = nextSessionId;
      setCurrentMessages(nextMessages);
      result.rerender(renderView());
    },
    rerenderActive(nextIsActive: boolean) {
      isActive = nextIsActive;
      result.rerender(renderView());
    },
    setScrollContainer(nextNode: HTMLElement) {
      Object.assign(scrollContainerRef, { current: nextNode });
    },
    rerenderWithFollowIntent(nextFollowIntent: boolean) {
      tailFollowIntent = nextFollowIntent;
      result.rerender(renderView());
    },
    rerenderWithMessages(
      nextMessages: Message[],
      nextSearchOptions: VirtualizedSearchOptions = {},
    ) {
      setCurrentMessages(nextMessages);
      result.rerender(renderView(nextSearchOptions));
    },
    rerenderWithWindow(nextMessages: Message[], nextMessageStartIndex: number) {
      setCurrentMessages(nextMessages);
      currentMessageStartIndex = nextMessageStartIndex;
      result.rerender(renderView());
    },
    rerenderWithSearch(nextSearchOptions: VirtualizedSearchOptions) {
      result.rerender(renderView(nextSearchOptions));
    },
    setClientHeight(nextValue: number) {
      clientHeight = nextValue;
      geometryCache = null;
    },
    setScrollTop(nextValue: number) {
      scrollTop = nextValue;
    },
  };
}

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

async function advanceIdleMountedRangeCompaction() {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(
      VIRTUALIZED_USER_SCROLL_ADJUSTMENT_COOLDOWN_MS + 1,
    );
  });
}

describe("committed transcript activation frames", () => {
  it("honors cancellation before a queued frame can outlive its fixture", async () => {
    const scheduler = createConversationFrameScheduler(false);
    const cancelled = vi.fn();
    const live = vi.fn();
    const id = scheduler.requestAnimationFrame(cancelled);
    scheduler.cancelAnimationFrame(id);
    scheduler.requestAnimationFrame(live);
    await Promise.resolve();
    expect(cancelled).not.toHaveBeenCalled();
    expect(live).toHaveBeenCalledTimes(1);
  });

  it("releases the activation reserve at its deadline without waiting for a measuring callback", () => {
    vi.useFakeTimers();
    const clock = vi.spyOn(performance, "now").mockReturnValue(0);
    const messages = makeTextMessages(307);
    const harness = renderVirtualizedHarness({
      messages,
      clientHeight: 729,
      slotHeight: () => 125.0625,
      tailFollowIntent: true,
      tailFollowIntentIsAuthoritative: true,
      preferInitialEstimatedBottomViewport: true,
      committedDomGeometry: true,
      manualAnimationFrames: true,
      modelPaneActivation: true,
    });
    const pin = () => act(() => {
      notifyMessageStackScrollWrite(harness.scrollNode, { scrollKind: "bottom_pin" });
    });
    try {
      const reserve = harness.container.querySelector(".virtualized-message-slot")!;
      expect(harness.container.querySelector(".is-measuring-post-activation")).not.toBeNull();
      clock.mockReturnValue(219);
      pin();
      expect(reserve.isConnected).toBe(true);
      clock.mockReturnValue(220);
      pin();
      expect(reserve.isConnected).toBe(false);

      // Returning to a tab starts a new lease instead of reusing the expired one.
      clock.mockReturnValue(1000);
      harness.rerenderWithSession("session-b", messages);
      const incomingReserve = harness.container.querySelector(".virtualized-message-slot")!;
      clock.mockReturnValue(1219);
      pin();
      expect(incomingReserve.isConnected).toBe(true);
      clock.mockReturnValue(1220);
      pin();
      expect(incomingReserve.isConnected).toBe(false);
    } finally {
      harness.unmount();
      harness.restore();
      clock.mockRestore();
    }
  });

  it("does not let activation coverage outlive an authoritative switch to STAY", () => {
    vi.useFakeTimers();
    const harness = renderVirtualizedHarness({
      messages: makeTextMessages(307),
      clientHeight: 729,
      slotHeight: () => 125.0625,
      tailFollowIntent: true,
      tailFollowIntentIsAuthoritative: true,
      preferInitialEstimatedBottomViewport: true,
      committedDomGeometry: true,
      manualAnimationFrames: true,
      modelPaneActivation: true,
    });
    try {
      const reserve = harness.container.querySelector(".virtualized-message-slot")!;
      harness.rerenderWithFollowIntent(false);
      // Even a stale bottom-pin notification must not retain a FOLLOW-only
      // reservation after the pane's explicit intent has become STAY.
      act(() => notifyMessageStackScrollWrite(harness.scrollNode, { scrollKind: "bottom_pin" }));
      expect(reserve.isConnected).toBe(false);
    } finally {
      harness.unmount();
      harness.restore();
    }
  });

  it("preserves the reader's anchor when an activation is interrupted and output continues", () => {
    vi.useFakeTimers();
    const messages = makeTextMessages(325);
    const harness = renderVirtualizedHarness({
      messages: messages.slice(0, 307),
      clientHeight: 729,
      slotHeight: () => 97,
      tailFollowIntent: true,
      tailFollowIntentIsAuthoritative: true,
      preferInitialEstimatedBottomViewport: true,
      committedDomGeometry: true,
      manualAnimationFrames: true,
      modelPaneActivation: true,
    });
    try {
      act(() => {
        notifyMessageStackUserScrollIntent(harness.scrollNode, {
          direction: "up", scrollKind: "incremental", viewportCanMove: true,
        });
        harness.setScrollTop(harness.scrollNode.scrollTop - 200);
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "incremental", scrollSource: "user",
        });
      });
      harness.rerenderWithFollowIntent(false);
      const anchor = harness.capturePaint().visible[0]!;
      expect(anchor).toBeDefined();
      for (let count = 308; count <= messages.length; count += 1) {
        harness.rerenderWithMessages(messages.slice(0, count));
        harness.advanceAnimationFrame();
        const current = harness.capturePaint().visible.find((slot) => slot.id === anchor.id);
        expect(current?.node).toBe(anchor.node);
        expect(current?.top).toBeCloseTo(anchor.top, 5);
      }
    } finally {
      harness.unmount();
      harness.restore();
    }
  });

  it("bounds coverage after a reveal aborts on a swapped container while appends continue", () => {
    vi.useFakeTimers();
    const clock = vi.spyOn(performance, "now").mockReturnValue(0);
    const messages = makeTextMessages(600);
    const harness = renderVirtualizedHarness({
      messages: messages.slice(0, 307),
      clientHeight: 729,
      slotHeight: () => 125.0625,
      tailFollowIntent: true,
      tailFollowIntentIsAuthoritative: true,
      preferInitialEstimatedBottomViewport: true,
      committedDomGeometry: true,
      manualAnimationFrames: true,
      modelPaneActivation: true,
    });
    try {
      act(() => {
        notifyMessageStackScrollWrite(harness.scrollNode, { scrollKind: "bottom_boundary" });
      });
      const revealFrame = harness.takeLatestAnimationFrame();
      // The measurement watchdog runs while a reveal frame is still pending.
      act(() => vi.advanceTimersByTime(150));
      expect(harness.container.querySelector(".is-measuring-post-activation")).not.toBeNull();
      harness.setScrollContainer(document.createElement("div"));
      revealFrame();
      harness.setScrollContainer(harness.scrollNode);
      expect(harness.container.querySelector(".is-measuring-post-activation")).not.toBeNull();

      // The old reveal's frame bailed. Delay its remaining timer as a busy or
      // background browser may do; elapsed time must bound coverage even when
      // that callback cannot clear the measuring flag for us.
      clock.mockReturnValue(221);
      const initialBandCount = harness.capturePaint().keys.length;
      for (let count = 315; count < messages.length; count += 8) {
        harness.rerenderWithMessages(messages.slice(0, count));
        act(() => {
          harness.scrollNode.scrollTop = harness.scrollNode.scrollHeight - 729;
          notifyMessageStackScrollWrite(harness.scrollNode, { scrollKind: "bottom_pin" });
        });
        expect(harness.capturePaint().keys.length).toBeLessThanOrEqual(initialBandCount + 2);
      }
    } finally {
      harness.unmount();
      harness.restore();
      clock.mockRestore();
    }
  });

  it("does not expose a clamp when a bottom pin replaces a resized reserve band with its old spacer", () => {
    vi.useFakeTimers();
    const messages = makeTextMessages(307);
    const heights = new Map<string, number>();
    const harness = renderVirtualizedHarness({
      messages,
      clientHeight: 729,
      slotHeight: (message) => heights.get(message.id) ?? 97,
      tailFollowIntent: true,
      preferInitialEstimatedBottomViewport: true,
      committedDomGeometry: true,
      manualAnimationFrames: true,
      modelPaneActivation: true,
    });
    try {
      for (let frame = 0; frame < 6; frame += 1) harness.advanceAnimationFrame();
      const before = harness.capturePaint();
      const reserveSlot = harness.container.querySelector<HTMLElement>(".virtualized-message-slot")!;
      expect(reserveSlot.getBoundingClientRect().bottom).toBeLessThan(0);
      const anchor = before.visible[0]!;
      // An image/expanded child can grow without changing message identity.
      // The committed card grows before its ResizeObserver measurement arrives.
      heights.set(reserveSlot.dataset.messageId!, 178);
      act(() => {
        // Commit the new card extent before the pane reads the DOM bottom.
        // An outer act alone batches the rerender until after that read.
        flushSync(() => harness.rerenderWithMessages(messages));
        harness.scrollNode.scrollTop = harness.scrollNode.scrollHeight - 729;
        notifyMessageStackScrollWrite(harness.scrollNode, { scrollKind: "bottom_pin" });
      });
      for (let frame = 0; frame < 6; frame += 1) {
        const paint = harness.capturePaint();
        expect(paint.visible.find((slot) => slot.id === anchor.id)?.top).toBeCloseTo(anchor.top, 5);
        expect(paint.bottomGap).toBeLessThan(1);
        harness.advanceAnimationFrame();
      }
    } finally {
      harness.unmount();
      harness.restore();
    }
  });

  it.each([0, 28461])("keeps the incoming resident tail in its first painted position after a keyed tab switch (start %i)", (messageStartIndex) => {
    vi.useFakeTimers();
    const messages = makeTextMessages(307);
    const harness = renderVirtualizedHarness({
      messages,
      messageStartIndex,
      clientHeight: 729,
      slotHeight: () => 125.0625,
      tailFollowIntent: true,
      preferInitialEstimatedBottomViewport: true,
      committedDomGeometry: true,
      manualAnimationFrames: true,
      modelPaneActivation: true,
    });
    try {
      for (let frame = 0; frame < 6; frame += 1) harness.advanceAnimationFrame();
      harness.rerenderWithSession("session-b", messages);
      const firstPaint = harness.capturePaint();
      expect(firstPaint.visible[firstPaint.visible.length - 1]?.id).toBe("message-307");
      expect(firstPaint.bottomGap).toBeLessThan(1);
      const anchor = firstPaint.visible[0]!;
      for (let frame = 0; frame < 6; frame += 1) {
        harness.advanceAnimationFrame();
        const paint = harness.capturePaint();
        expect(paint.visible.map((slot) => slot.id), JSON.stringify({
          frame,
          first: { top: firstPaint.scrollTop, height: firstPaint.height, keys: firstPaint.keys },
          next: { top: paint.scrollTop, height: paint.height, gap: paint.bottomGap, keys: paint.keys },
          clamps: harness.nativeClamps,
        })).toEqual(firstPaint.visible.map((slot) => slot.id));
        expect(paint.bottomGap).toBeLessThan(1);
        expect(paint.visible.find((slot) => slot.id === anchor.id)?.top).toBeCloseTo(anchor.top, 5);
      }
    } finally {
      harness.unmount();
      harness.restore();
    }
  });

  it.each([307, 312])("keeps existing cards and only advances by appended extent in the same active tab (%i residents)", (count) => {
    vi.useFakeTimers();
    const messages = makeTextMessages(count + 1);
    const addedExtent = 97 + VIRTUALIZED_MESSAGE_GAP_PX;
    const harness = renderVirtualizedHarness({
      messages: messages.slice(0, count),
      clientHeight: 729,
      slotHeight: () => 97,
      tailFollowIntent: true,
      preferInitialEstimatedBottomViewport: true,
      committedDomGeometry: true,
      manualAnimationFrames: true,
      modelPaneActivation: true,
    });
    try {
      for (let frame = 0; frame < 6; frame += 1) harness.advanceAnimationFrame();
      const before = harness.capturePaint();
      expect(before.bottomGap).toBeLessThan(1);
      harness.rerenderWithMessages(messages);
      for (let frame = 0; frame < 6; frame += 1) {
        const paint = harness.capturePaint();
        expect(paint.visible.length).toBeGreaterThan(0);
        for (const previous of before.visible) {
          const current = paint.visible.find((slot) => slot.id === previous.id);
          if (previous.bottom - addedExtent <= 0) continue;
          expect(current?.node).toBe(previous.node);
          expect(current?.top).toBeCloseTo(previous.top - addedExtent, 5);
        }
        expect(paint.bottomGap).toBeLessThan(1);
        harness.advanceAnimationFrame();
      }
    } finally {
      harness.unmount();
      harness.restore();
    }
  });
});

describe("VirtualizedConversationMessageList foundation", () => {
  it("preserves a pointer lease across listener rerenders and clears it on unmount", () => {
    const harness = renderVirtualizedHarness({
      clientHeight: 100,
      initialScrollTop: 400,
      messages: makeTextMessages(8),
      scrollHeight: () => 1_000,
    });

    try {
      claimMessageStackNativeScrollOwnership(
        harness.scrollNode,
        { direction: null, owner: "pointer" },
        5_000,
      );
      act(() => {
        harness.rerenderWithMessages(makeTextMessages(9));
      });
      expect(
        peekMessageStackNativeScrollOwnership(harness.scrollNode),
      ).toEqual({ direction: null, owner: "pointer" });

      harness.unmount();
      expect(
        peekMessageStackNativeScrollOwnership(harness.scrollNode),
      ).toBeNull();
    } finally {
      harness.restore();
    }
  });

  it("keeps a landing lease through a same-burst no-op and lets opposite input supersede it", () => {
    const harness = renderVirtualizedHarness({
      clientHeight: 100,
      initialScrollTop: 900,
      messages: makeTextMessages(8),
      scrollHeight: () => 1_000,
      tailFollowIntent: true,
    });

    try {
      claimMessageStackNativeScrollOwnership(
        harness.scrollNode,
        { direction: "down", owner: "touch" },
        MESSAGE_STACK_BOTTOM_FOLLOW_SCROLL_MS,
      );
      act(() => {
        fireEvent.wheel(harness.scrollNode, { deltaY: 40 });
      });
      expect(
        peekMessageStackNativeScrollOwnership(harness.scrollNode),
      ).toEqual({ direction: "down", owner: "touch" });

      harness.setScrollTop(800);
      act(() => {
        fireEvent.wheel(harness.scrollNode, { deltaY: -40 });
      });
      expect(
        peekMessageStackNativeScrollOwnership(harness.scrollNode),
      ).toEqual({ direction: "up", owner: "wheel" });
    } finally {
      harness.unmount();
      harness.restore();
    }
  });

  it("keeps tail-follow passive when viewport growth clamps a wheel-returned bottom", async () => {
    let currentScrollHeight = 1_000;
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = {
      current: null,
    };
    const harness = renderVirtualizedHarness({
      clientHeight: 100,
      initialScrollTop: 900,
      messages: makeTextMessages(24),
      scrollHeight: () => currentScrollHeight,
      tailFollowIntent: true,
      virtualizerHandleRef,
    });

    try {
      await waitFor(() => expect(virtualizerHandleRef.current).not.toBeNull());
      vi.useFakeTimers();

      act(() => {
        fireEvent.wheel(harness.scrollNode, { deltaY: -100 });
        harness.setScrollTop(800);
        fireEvent.scroll(harness.scrollNode);
        fireEvent.wheel(harness.scrollNode, { deltaY: 100 });
        harness.setScrollTop(900);
        fireEvent.scroll(harness.scrollNode);
      });
      await advanceIdleMountedRangeCompaction();

      const generationAtBottom =
        virtualizerHandleRef.current!.getUserScrollGeneration();
      const userIntentEvents = vi.fn();
      harness.scrollNode.addEventListener(
        MESSAGE_STACK_USER_SCROLL_INTENT_EVENT,
        userIntentEvents,
      );
      const timerCountAtBottom = vi.getTimerCount();

      act(() => {
        harness.setClientHeight(140);
        harness.setScrollTop(860);
        fireEvent.scroll(harness.scrollNode);
      });

      expect(
        virtualizerHandleRef.current!.getUserScrollGeneration(),
      ).toBe(generationAtBottom);
      expect(userIntentEvents).not.toHaveBeenCalled();
      expect(vi.getTimerCount()).toBe(timerCountAtBottom);

      harness.scrollWrites.length = 0;
      act(() => {
        currentScrollHeight = 1_100;
        harness.rerenderWithMessages([
          ...makeTextMessages(24),
          {
            author: "assistant",
            id: "message-25",
            text: "Streaming tail after the viewport clamp",
            timestamp: "10:25",
            type: "text",
          },
        ]);
      });

      expect(harness.scrollWrites).toContain(960);
    } finally {
      harness.unmount();
      harness.restore();
    }
  });

  it("keeps an explicit user scroll detached inside the sticky layout band", async () => {
    const messages = makeTextMessages(80);
    let scrollHeight = 5_000;
    const harness = renderVirtualizedHarness({
      clientHeight: 500,
      initialScrollTop: 4_460,
      messages,
      scrollHeight: () => scrollHeight,
      tailFollowIntent: true,
    });

    try {
      act(() => {
        harness.setScrollTop(4_460);
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "incremental",
          scrollSource: "user",
        });
      });
      expect(harness.scrollTop).toBe(4_460);

      scrollHeight = 5_200;
      act(() => {
        harness.rerenderWithMessages([
          ...messages,
          {
            author: "assistant",
            id: "message-81",
            text: "Message 81",
            timestamp: "10:81",
            type: "text",
          },
        ]);
      });
      await act(async () => {
        await Promise.resolve();
      });

      expect(harness.scrollTop).toBe(4_460);
    } finally {
      harness.unmount();
      harness.restore();
    }
  });

  it("does not manufacture bottom authority when shrink geometry reaches an unchanged detached position", async () => {
    const messages = makeTextMessages(24);
    let scrollHeight = 1_000;
    const harness = renderVirtualizedHarness({
      clientHeight: 100,
      initialScrollTop: 900,
      messages,
      scrollHeight: () => scrollHeight,
      tailFollowIntent: true,
    });

    try {
      await waitFor(() => {
        expect(screen.getByText("message-24")).toBeInTheDocument();
      });
      vi.useFakeTimers();

      act(() => {
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "bottom_follow",
        });
        notifyMessageStackUserScrollIntent(harness.scrollNode, {
          direction: "up",
          scrollKind: "incremental",
          viewportCanMove: true,
        });
        harness.setScrollTop(860);
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "incremental",
          scrollSource: "user",
        });
        // Consume the native event that corresponds to the explicit write.
        fireEvent.scroll(harness.scrollNode);
      });

      act(() => {
        // A measurement shrink makes 860 the physical bottom without any
        // downward reader movement. This second native event must not turn
        // detached authority back into bottom-follow authority.
        scrollHeight = 960;
        fireEvent.scroll(harness.scrollNode);
      });
      await advanceIdleMountedRangeCompaction();
      harness.scrollWrites.length = 0;

      act(() => {
        scrollHeight = 1_000;
        harness.rerenderWithMessages([
          ...messages,
          {
            author: "assistant",
            id: "message-25",
            text: "Message 25 after geometry recovers",
            timestamp: "10:25",
            type: "text",
          },
        ]);
      });
      await act(async () => {
        await Promise.resolve();
        await Promise.resolve();
      });

      expect(harness.scrollTop).toBe(860);
      expect(harness.scrollWrites).not.toContain(900);
    } finally {
      harness.unmount();
      harness.restore();
    }
  });

  it("does not treat a delayed opposite native tick as reader-owned bottom reentry", async () => {
    const messages = makeTextMessages(24);
    let scrollHeight = 1_000;
    const harness = renderVirtualizedHarness({
      clientHeight: 100,
      initialScrollTop: 900,
      messages,
      scrollHeight: () => scrollHeight,
      tailFollowIntent: true,
    });

    try {
      await waitFor(() => {
        expect(screen.getByText("message-24")).toBeInTheDocument();
      });
      vi.useFakeTimers();

      act(() => {
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "bottom_follow",
        });
        notifyMessageStackUserScrollIntent(harness.scrollNode, {
          direction: "up",
          scrollKind: "incremental",
          viewportCanMove: true,
        });
        harness.setScrollTop(860);
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "incremental",
          scrollSource: "user",
        });
        fireEvent.scroll(harness.scrollNode);

        // No newer wheel/touch/pointer input owns this movement. It models a
        // final stale tick from the smooth bottom-follow that ArrowUp canceled.
        harness.setScrollTop(900);
        fireEvent.scroll(harness.scrollNode);
      });
      await advanceIdleMountedRangeCompaction();
      harness.scrollWrites.length = 0;

      act(() => {
        scrollHeight = 1_040;
        harness.rerenderWithMessages([
          ...messages,
          {
            author: "assistant",
            id: "message-25",
            text: "Message 25 after a stale native tick",
            timestamp: "10:25",
            type: "text",
          },
        ]);
      });
      await act(async () => {
        await Promise.resolve();
        await Promise.resolve();
      });

      expect(harness.scrollWrites).not.toContain(940);
    } finally {
      harness.unmount();
      harness.restore();
    }
  });

  it("only scans mounted pages that have a reusable measurement", () => {
    const harness = renderVirtualizedHarness({
      messages: makeTextMessages(8),
    });
    const querySelectorAllSpy = vi.spyOn(Element.prototype, "querySelectorAll");
    querySelectorAllSpy.mockClear();

    try {
      harness.rerenderWithMessages(makeTextMessages(16));

      const mountedPageScans = querySelectorAllSpy.mock.calls.filter(
        ([selector]) => selector === ".virtualized-message-page[data-page-key]",
      );
      // The former last page has a real measurement whose trailing-gap
      // identity changed, so it legitimately checks whether that measurement
      // can survive the append. The newly created unmeasured page must not add
      // a second DOM scan.
      expect(mountedPageScans).toHaveLength(1);
    } finally {
      querySelectorAllSpy.mockRestore();
      harness.unmount();
      harness.restore();
    }
  });

  describe("resolvePrependedMessageCount", () => {
    it.each([
      {
        name: "cross-session window",
        previousIds: ["message-3", "message-4"],
        currentMessages: makeTextMessages(5),
        sessionId: "session-b",
        expected: null,
      },
      {
        name: "empty previous window",
        previousIds: [],
        currentMessages: makeTextMessages(5),
        sessionId: "session-a",
        expected: null,
      },
      {
        name: "no growth",
        previousIds: ["message-1", "message-2"],
        currentMessages: makeTextMessages(2),
        sessionId: "session-a",
        expected: null,
      },
      {
        name: "partial overlap",
        previousIds: ["message-3", "message-4"],
        currentMessages: [
          ...makeTextMessages(3),
          {
            ...makeTextMessages(1)[0]!,
            id: "message-5",
          },
        ],
        sessionId: "session-a",
        expected: null,
      },
      {
        name: "no first-message match",
        previousIds: ["message-8", "message-9"],
        currentMessages: makeTextMessages(5),
        sessionId: "session-a",
        expected: null,
      },
      {
        name: "contiguous match at index 0",
        previousIds: ["message-1", "message-2"],
        currentMessages: makeTextMessages(5),
        sessionId: "session-a",
        expected: null,
      },
      {
        name: "contiguous prepend match",
        previousIds: ["message-3", "message-4"],
        currentMessages: makeTextMessages(5),
        sessionId: "session-a",
        expected: 2,
      },
    ])("$name", ({ previousIds, currentMessages, sessionId, expected }) => {
      expect(
        resolvePrependedMessageCount(
          {
            ids: previousIds,
            sessionId: "session-a",
          },
          currentMessages,
          sessionId,
        ),
      ).toBe(expected);
    });
  });

  it("handles a prepend that crosses a non-aligned first page", async () => {
    const messages = makeTextMessages(8);
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = {
      current: null,
    };
    const harness = renderVirtualizedHarness({
      initialScrollTop: 120,
      messageStartIndex: 9,
      messages: messages.slice(6),
      virtualizerHandleRef,
    });

    try {
      await waitFor(() => {
        expect(virtualizerHandleRef.current).not.toBeNull();
      });

      act(() => {
        harness.rerenderWithWindow(messages, 3);
      });

      expect(Number.isFinite(harness.scrollTop)).toBe(true);
      act(() => {
        expect(virtualizerHandleRef.current!.jumpToMessageIndex(6)).toBe(true);
      });
      await waitFor(() => {
        expect(screen.getByText("message-7")).toBeInTheDocument();
      });
    } finally {
      harness.unmount();
      harness.restore();
    }
  });

  it("advances the shared generation when imperative user navigation begins", async () => {
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = {
      current: null,
    };
    const harness = renderVirtualizedHarness({
      messages: makeTextMessages(80),
      virtualizerHandleRef,
    });

    try {
      await waitFor(() => expect(virtualizerHandleRef.current).not.toBeNull());
      const handle = virtualizerHandleRef.current!;
      const capturedRestore = {
        anchor: null,
        scrollHeight: 8_000,
        scrollTop: 1_200,
        writeIntent: "mounted-range" as const,
        userScrollGeneration: handle.getUserScrollGeneration(),
      };
      expect(
        mountedPrependRestoreIsCurrent(
          capturedRestore,
          handle.getUserScrollGeneration(),
        ),
      ).toBe(true);

      const origins: unknown[] = [];
      harness.scrollNode.addEventListener(MESSAGE_STACK_NAVIGATION_START_EVENT, (event) => {
        origins.push(event instanceof CustomEvent ? event.detail?.origin : null);
      });
      const origin = {};
      const navigationGeneration = handle.beginUserScrollNavigation(origin);

      expect(navigationGeneration).toBe(handle.getUserScrollGeneration());
      expect(origins).toEqual([origin]);
      expect(
        mountedPrependRestoreIsCurrent(
          capturedRestore,
          handle.getUserScrollGeneration(),
        ),
      ).toBe(false);
      handle.beginUserScrollNavigation();
      expect(origins).toEqual([origin, undefined]);
    } finally {
      harness.unmount();
      harness.restore();
    }
  });

  it("expires cached scroll kind after bottom re-entry", () => {
    expect(resolveNativeScrollKind("incremental", -1_000, 500)).toBe(
      "incremental",
    );
    expect(
      resolveNativeScrollKind(resolveBottomReentryScrollKind(), -1_000, 500),
    ).toBe("seek");
  });

  it("caches estimated message heights until width bucket or expanded prompt state changes", () => {
    const message: Message = {
      id: "message-expanded",
      type: "text",
      timestamp: "10:01",
      author: "you",
      text: "Review the implementation.",
      expandedText: "Review the implementation.\n\nInclude edge cases.",
    };
    const cache = new WeakMap<Message, EstimatedMessageHeightEntry>();
    const estimateHeight = vi
      .fn<typeof estimateConversationMessageHeight>()
      .mockReturnValueOnce(120)
      .mockReturnValueOnce(160)
      .mockReturnValueOnce(220);

    expect(
      resolveEstimatedConversationMessageHeight(cache, message, {
        expandedPromptOpen: false,
        estimateHeight,
        viewportWidth: 640.2,
      }),
    ).toBe(120);
    expect(
      resolveEstimatedConversationMessageHeight(cache, message, {
        expandedPromptOpen: false,
        estimateHeight,
        viewportWidth: 640.4,
      }),
    ).toBe(120);
    expect(estimateHeight).toHaveBeenCalledTimes(1);

    expect(
      resolveEstimatedConversationMessageHeight(cache, message, {
        expandedPromptOpen: false,
        estimateHeight,
        viewportWidth: 641,
      }),
    ).toBe(160);
    expect(estimateHeight).toHaveBeenCalledTimes(2);
    expect(estimateHeight.mock.calls[1]?.[1]).toMatchObject({
      availableWidthPx: 641,
      expandedPromptOpen: false,
    });

    expect(
      resolveEstimatedConversationMessageHeight(cache, message, {
        expandedPromptOpen: true,
        estimateHeight,
        viewportWidth: 641,
      }),
    ).toBe(220);
    expect(estimateHeight).toHaveBeenCalledTimes(3);
    expect(estimateHeight.mock.calls[2]?.[1]).toMatchObject({
      availableWidthPx: 641,
      expandedPromptOpen: true,
    });
  });

  it("exposes a layout snapshot and explicit jump helpers", async () => {
    const messages = makeTextMessages(48);
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = {
      current: null,
    };
    const harness = renderVirtualizedHarness({
      messages,
      virtualizerHandleRef,
    });

    try {
      await waitFor(() => {
        expect(virtualizerHandleRef.current).not.toBeNull();
      });

      const initialSnapshot = virtualizerHandleRef.current!.getLayoutSnapshot();
      expect(initialSnapshot.sessionId).toBe("session-a");
      expect(initialSnapshot.messageCount).toBe(messages.length);
      expect(initialSnapshot.messages[0]).toMatchObject({
        messageId: "message-1",
        messageIndex: 0,
        pageIndex: 0,
      });
      expect(
        initialSnapshot.messages[initialSnapshot.messages.length - 1],
      ).toMatchObject({
        messageId: "message-48",
        messageIndex: 47,
      });

      act(() => {
        expect(
          virtualizerHandleRef.current!.jumpToMessageIndex(0, {
            align: "start",
            flush: true,
          }),
        ).toBe(true);
      });

      expect(harness.scrollTop).toBe(0);
      expect(screen.getByText("message-1")).toBeInTheDocument();

      act(() => {
        expect(
          virtualizerHandleRef.current!.jumpToMessageId("message-32", {
            align: "center",
            flush: true,
          }),
        ).toBe(true);
      });

      await waitFor(() => {
        expect(screen.getByText("message-32")).toBeInTheDocument();
      });
      expect(harness.scrollTop).toBeGreaterThan(0);
      expect(virtualizerHandleRef.current!.jumpToMessageIndex(-1)).toBe(false);
      expect(
        virtualizerHandleRef.current!.jumpToMessageId("missing-message"),
      ).toBe(false);
    } finally {
      harness.restore();
    }
  });

  it.each([8, 15])("centers unmounted history target %i on the first write", (index) => {
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = { current: null };
    const harness = renderVirtualizedHarness({
      messages: makeTextMessages(64), virtualizerHandleRef, manualAnimationFrames: true,
      slotHeight: (message) => estimateConversationMessageHeight(message, { availableWidthPx: 1_000 }),
    });
    try {
      const handle = virtualizerHandleRef.current!;
      const layout = handle.getLayoutSnapshot();
      const target = layout.messages[index]!;
      const slot = () => harness.container.querySelector<HTMLElement>(`[data-message-id="${target.messageId}"]`);
      expect(slot()).toBeNull();
      harness.scrollWrites.length = 0;
      act(() => {
        handle.beginUserScrollNavigation();
        expect(handle.jumpToMessageIndex(target.messageIndex, {
          align: "center", flush: true, preserveDetachedAuthority: true,
        })).toBe(true);
      });
      const center = (harness.scrollNode.clientHeight - target.estimatedHeightPx) / 2;
      expect.soft(harness.scrollWrites[0]).toBe(target.estimatedTopPx - center);
      expect(slot()?.getBoundingClientRect().top).toBe(center);
    } finally {
      harness.restore();
    }
  });

  it("restores a mounted message at its exact saved viewport offset", async () => {
    const messages = makeTextMessages(48);
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = {
      current: null,
    };
    const harness = renderVirtualizedHarness({
      messages,
      virtualizerHandleRef,
    });

    try {
      await waitFor(() => {
        expect(virtualizerHandleRef.current).not.toBeNull();
      });
      act(() => {
        expect(
          virtualizerHandleRef.current!.jumpToMessageId("message-32", {
            align: "start",
            flush: true,
          }),
        ).toBe(true);
      });
      await waitFor(() => {
        expect(
          harness.container.querySelector('[data-message-id="message-32"]'),
        ).not.toBeNull();
      });

      act(() => {
        expect(
          virtualizerHandleRef.current!.restoreViewportAnchor({
            messageId: "message-32",
            viewportOffsetPx: 20,
          }),
        ).toBe(true);
      });

      const restoredSlot = harness.container.querySelector(
        '[data-message-id="message-32"]',
      );
      expect(restoredSlot?.getBoundingClientRect().top).toBe(20);
    } finally {
      harness.restore();
    }
  });

  it.each([false, true])("confirms a scoped restore only after the real slot reaches its offset (cancel=%s)", (cancel) => {
    const messages = makeTextMessages(48);
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = { current: null };
    let extent = 1_000;
    let anchorTop = 1_480.5;
    const restored = vi.fn();
    const harness = renderVirtualizedHarness({
      messages, virtualizerHandleRef, manualAnimationFrames: true,
      scrollHeight: () => extent,
      slotRect: (message, _index, top) => message.id === "message-32"
        ? { top: anchorTop - top, height: 80 } : null,
    });
    const descriptor = Object.getOwnPropertyDescriptor(harness.scrollNode, "scrollTop")!;
    Object.defineProperty(harness.scrollNode, "scrollTop", {
      ...descriptor,
      set: (value: number) => descriptor.set!.call(harness.scrollNode, Math.min(Math.max(value, 0), extent - 500)),
    });
    try {
      harness.scrollWrites.length = 0;
      act(() => {
        expect(virtualizerHandleRef.current!.restoreViewportAnchor(
          { messageId: "message-32", viewportOffsetPx: -12.25 },
          { isCurrent: () => true, beforeRestore: () => {}, onRestored: restored },
        )).toBe(true);
      });
      expect(restored).not.toHaveBeenCalled();
      // The first request really ran and reached the native limit. Token-only
      // commits cannot keep asking for the same unreachable reading offset.
      expect(harness.scrollTop).toBe(500);
      expect(harness.scrollWrites).toHaveLength(1);
      harness.rerenderWithMessages(messages.map((message) => ({ ...message })));
      harness.rerenderWithMessages(messages.map((message) => ({ ...message })));
      expect(harness.scrollWrites).toHaveLength(1);
      expect(restored).not.toHaveBeenCalled();
      if (cancel) act(() => { virtualizerHandleRef.current!.beginUserScrollNavigation(); });
      extent = 3_000;
      anchorTop = 1_735.5;
      harness.rerenderWithMessages(messages.map((message) => ({ ...message })));
      if (cancel) {
        expect(restored).not.toHaveBeenCalled();
        expect(harness.scrollTop).not.toBe(1_747.75);
      } else {
        const slot = harness.container.querySelector('[data-message-id="message-32"]');
        expect(slot).not.toBeNull();
        expect(slot!.getBoundingClientRect().top).toBe(-12.25);
        expect(restored).toHaveBeenCalledTimes(1);
        harness.rerenderWithMessages(messages.map((message) => ({ ...message })));
        expect(restored).toHaveBeenCalledTimes(1);
      }
    } finally {
      harness.restore();
    }
  });

  it.each([
    { target: "message-24", mounted: false },
    { target: "message-32", mounted: true },
  ])("keeps an earlier jump while the previous card is pending (target mounted=$mounted)", ({ target, mounted }) => {
    const messages = makeTextMessages(80);
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = { current: null };
    const harness = renderVirtualizedHarness({
      messages, virtualizerHandleRef, manualAnimationFrames: true,
      slotHeight: (message) => estimateConversationMessageHeight(message, { availableWidthPx: 1_000 }),
    });
    try {
      const jump = (id: string) => act(() => {
        const handle = virtualizerHandleRef.current!;
        handle.beginUserScrollNavigation();
        expect(handle.jumpToMessageId(id, { align: "start", flush: true })).toBe(true);
      });
      jump("message-48");
      fireEvent.scroll(harness.scrollNode);
      const previous = harness.container.querySelector<HTMLElement>('[data-message-id="message-48"]')!;
      expect(previous.getBoundingClientRect().top).toBe(0);
      previous.querySelector("article")!.setAttribute("data-deferred-content-pending", "true");
      const targetSlot = () => harness.container.querySelector<HTMLElement>(`[data-message-id="${target}"]`);
      expect(Boolean(targetSlot())).toBe(mounted);
      jump(target);
      expect(previous.isConnected).toBe(true);
      expect(targetSlot()?.getBoundingClientRect().top).toBe(0);
      fireEvent.scroll(harness.scrollNode);
      harness.advanceAnimationFrame();
      harness.rerenderWithMessages(messages.map((message) => ({ ...message })));
      expect(targetSlot()?.getBoundingClientRect().top).toBe(0);
    } finally {
      harness.restore();
    }
  });

  it("reports the preserved point before native scroll when a spacer replaces a resized page", async () => {
    vi.useFakeTimers();
    const harness = renderVirtualizedHarness({
      messages: makeTextMessages(48), clientHeight: 300,
      committedDomGeometry: true, manualAnimationFrames: true,
      slotHeight: () => 125.0625,
    });
    try {
      act(() => {
        harness.setScrollTop(2_400);
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "page_jump", scrollSource: "user",
        });
      });
      fireEvent.scroll(harness.scrollNode);
      consumeMessageStackVirtualizerPositionCorrection(harness.scrollNode);
      // Compaction beats the resize observer for a row above the viewport.
      const first = harness.container.querySelector<HTMLElement>('[data-message-id="message-1"]')!;
      first.querySelector<HTMLElement>("[data-fixture-height]")!.dataset.fixtureHeight = "105.0625";
      const before = harness.capturePaint();
      const reader = before.visible[0]!;
      const landings: unknown[] = [];
      harness.scrollNode.addEventListener(MESSAGE_STACK_READER_LANDING_EVENT, (event) => {
        if (event instanceof CustomEvent) landings.push({ ...event.detail, top: harness.scrollTop });
      });
      await advanceIdleMountedRangeCompaction();
      expect(harness.scrollTop).toBe(before.scrollTop + 20.5);
      expect(reader.node.getBoundingClientRect().top).toBe(reader.top);
      expect(landings).toContainEqual({
        state: "corrected", top: harness.scrollTop,
        anchor: { messageId: reader.id, viewportOffsetPx: reader.top },
      });
    } finally {
      harness.restore();
    }
  });

  it("compensates growth after a fractional spacer change skips the scroll write", async () => {
    vi.useFakeTimers();
    const harness = renderVirtualizedHarness({
      messages: makeTextMessages(48), clientHeight: 300,
      committedDomGeometry: true, manualAnimationFrames: true,
      slotHeight: () => 125.0625,
    });
    try {
      act(() => {
        harness.setScrollTop(2_400);
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "page_jump", scrollSource: "user",
        });
      });
      fireEvent.scroll(harness.scrollNode);
      // The pane consumes any correction on that native scroll.
      consumeMessageStackVirtualizerPositionCorrection(harness.scrollNode);
      const before = harness.scrollTop;
      const reader = harness.capturePaint().visible[0]!;
      harness.scrollWrites.length = 0;
      // Replacing eight fractional rows with a rounded spacer moves the
      // reader by half a pixel, too little to warrant a scroll write.
      await advanceIdleMountedRangeCompaction();
      const offset = reader.node.getBoundingClientRect().top;
      expect(offset - reader.top).toBe(0.5);
      expect(harness.scrollWrites).toEqual([]);

      const earlier = harness.container.querySelector<HTMLElement>('[data-message-id="message-9"]')!;
      earlier.querySelector<HTMLElement>("[data-fixture-height]")!.dataset.fixtureHeight = "325.0625";
      act(() => harness.resizeCallbacks.get(earlier)!([], {} as ResizeObserver));
      harness.advanceAnimationFrame();
      expect(reader.node.getBoundingClientRect().top).toBe(offset);
      expect(harness.scrollTop).toBe(before + 200);
    } finally {
      harness.restore();
    }
  });

  it("compensates fractional growth on an earlier page while the reader's image loads", () => {
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = { current: null };
    let firstHeight = 79.625;
    const harness = renderVirtualizedHarness({
      messages: makeTextMessages(24), virtualizerHandleRef, manualAnimationFrames: true,
      slotHeight: (message) => message.id === "message-1" ? firstHeight : 80,
    });
    try {
      const slot = (id: number) => harness.container.querySelector<HTMLElement>(`[data-message-id="message-${id}"]`)!;
      const earlier = slot(1);
      const reader = slot(10);
      expect(reader.closest(".virtualized-message-page")).not.toBe(earlier.closest(".virtualized-message-page"));
      reader.querySelector("article")!.setAttribute("data-deferred-content-pending", "true");
      const restored = vi.fn();
      act(() => {
        expect(virtualizerHandleRef.current!.restoreViewportAnchor(
          { messageId: "message-10", viewportOffsetPx: -40 },
          { isCurrent: () => true, beforeRestore: () => {}, onRestored: restored },
        )).toBe(true);
      });
      expect(restored).not.toHaveBeenCalled();
      expect(reader.getBoundingClientRect().top).toBe(-40);
      // Only the previous page reports. Its rounded total stays unchanged.
      firstHeight = 80.375;
      act(() => harness.resizeCallbacks.get(earlier)!([], {} as ResizeObserver));
      expect(reader.getBoundingClientRect().top).toBe(-40);
      expect(restored).not.toHaveBeenCalled();
    } finally {
      harness.restore();
    }
  });

  it("publishes committed anchor availability to a subscriber without a parent retry", () => {
    const messages = makeTextMessages(48);
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = { current: null };
    const harness = renderVirtualizedHarness({
      messages: messages.slice(0, 8), virtualizerHandleRef, manualAnimationFrames: true,
    });
    const committedCounts: number[] = [];
    const unsubscribe = virtualizerHandleRef.current!.subscribeToCommittedLayout!(() => {
      committedCounts.push(virtualizerHandleRef.current!.getLayoutSnapshot().messageCount);
    });
    try {
      harness.rerenderWithMessages(messages);
      expect(committedCounts).toContain(48);
      unsubscribe();
      committedCounts.length = 0;
      harness.rerenderWithMessages(messages.slice(0, 16));
      expect(committedCounts).toEqual([]);
    } finally {
      unsubscribe();
      harness.restore();
    }
  });

  it("retains an accepted identity when its mounted slot is unavailable in the first layout pass", () => {
    const messages = makeTextMessages(48);
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = { current: null };
    const harness = renderVirtualizedHarness({
      messages, virtualizerHandleRef, manualAnimationFrames: true,
      slotRect: (message, _index, top) => message.id === "message-32"
        ? { height: 80, top: 2_245.25 - top } : null,
    });
    const restored = vi.fn();
    try {
      act(() => {
        virtualizerHandleRef.current!.jumpToMessageId("message-32", { align: "start", flush: true });
      });
      const slot = harness.container.querySelector<HTMLElement>('[data-message-id="message-32"]')!;
      expect(slot).not.toBeNull();
      // Simulate the committed map leading the DOM slot. No matching slot may
      // satisfy completion, even when the estimate happens to be reachable.
      slot.removeAttribute("data-message-id");
      act(() => {
        expect(virtualizerHandleRef.current!.restoreViewportAnchor(
          { messageId: "message-32", viewportOffsetPx: 18.375 },
          { isCurrent: () => true, beforeRestore: () => {}, onRestored: restored },
        )).toBe(true);
      });
      expect(restored).not.toHaveBeenCalled();
      slot.dataset.messageId = "message-32";
      harness.rerenderWithMessages(messages.map((message) => ({ ...message })));
      expect(slot.isConnected).toBe(true);
      expect(slot.getBoundingClientRect().top).toBe(18.375);
      expect(restored).toHaveBeenCalledTimes(1);
    } finally {
      harness.restore();
    }
  });

  it("does not announce a position restore when the anchor jump fails", async () => {
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = {
      current: null,
    };
    const harness = renderVirtualizedHarness({
      messages: makeTextMessages(48),
      virtualizerHandleRef,
    });
    const scrollKinds: Array<string | undefined> = [];
    harness.scrollNode.addEventListener(
      MESSAGE_STACK_SCROLL_WRITE_EVENT,
      (event) => {
        scrollKinds.push(
          (event as CustomEvent<{ scrollKind?: string }>).detail?.scrollKind,
        );
      },
    );

    try {
      await waitFor(() => {
        expect(virtualizerHandleRef.current).not.toBeNull();
      });

      act(() => {
        expect(
          virtualizerHandleRef.current!.restoreViewportAnchor({
            messageId: "missing-message",
            viewportOffsetPx: 20,
          }),
        ).toBe(false);
      });

      expect(scrollKinds).not.toContain("position_restore");
    } finally {
      harness.restore();
    }
  });

  it("keeps a restored anchor detached inside the sticky-bottom band", async () => {
    const messages = makeTextMessages(56);
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = {
      current: null,
    };
    const harness = renderVirtualizedHarness({
      clientHeight: 500,
      messages,
      scrollHeight: () => 5_000,
      slotRect: (message, _messageIndex, scrollTop) =>
        message.id === "message-48"
          ? { height: 80, top: 4_480 - scrollTop }
          : null,
      virtualizerHandleRef,
    });

    try {
      await waitFor(() => {
        expect(virtualizerHandleRef.current).not.toBeNull();
      });
      act(() => {
        expect(
          virtualizerHandleRef.current!.jumpToMessageId("message-48", {
            align: "start",
            flush: true,
          }),
        ).toBe(true);
      });
      await waitFor(() => {
        expect(
          harness.container.querySelector('[data-message-id="message-48"]'),
        ).not.toBeNull();
      });

      await act(async () => {
        expect(
          virtualizerHandleRef.current!.restoreViewportAnchor({
            messageId: "message-48",
            viewportOffsetPx: 20,
          }),
        ).toBe(true);
        await Promise.resolve();
      });

      expect(harness.scrollTop).toBe(4_460);
      expect(
        harness.container
          .querySelector('[data-message-id="message-48"]')
          ?.getBoundingClientRect().top,
      ).toBe(20);
    } finally {
      harness.restore();
    }
  });

  it("mounts a long active transcript from the estimated bottom window", async () => {
    const messages = makeTextMessages(240);
    const harness = renderVirtualizedHarness({
      clientHeight: 500,
      messages,
      preferInitialEstimatedBottomViewport: true,
    });

    try {
      await waitFor(() => {
        expect(screen.getByText("message-240")).toBeInTheDocument();
      });

      expect(screen.queryByText("message-1")).not.toBeInTheDocument();
      const mountedSlotCount = harness.container.querySelectorAll(
        ".virtualized-message-slot",
      ).length;
      expect(mountedSlotCount).toBeGreaterThanOrEqual(4);
      expect(mountedSlotCount).toBeLessThanOrEqual(16);
      expect(harness.scrollTop).toBeGreaterThan(20_000);
    } finally {
      harness.restore();
    }
  });

  it("keeps one real DOM bottom target while pinned measurements settle", async () => {
    const clientHeight = 500;
    const realScrollHeight = 30_000;
    const realBottom = realScrollHeight - clientHeight;
    const harness = renderVirtualizedHarness({
      clientHeight,
      messages: makeTextMessages(240),
      preferInitialEstimatedBottomViewport: true,
      scrollHeight: () => realScrollHeight,
      slotHeight: () => 120,
    });

    try {
      await waitFor(() => {
        expect(screen.getByText("message-240")).toBeInTheDocument();
        expect(harness.scrollTop).toBe(realBottom);
      });

      await act(async () => {
        for (const callback of new Set(harness.resizeCallbacks.values())) {
          callback(
            [] as unknown as ResizeObserverEntry[],
            {} as ResizeObserver,
          );
        }
        await new Promise((resolve) => window.setTimeout(resolve, 170));
      });

      expect(harness.scrollTop).toBe(realBottom);
      expect(new Set(harness.scrollWrites)).toEqual(new Set([realBottom]));
    } finally {
      harness.restore();
    }
  });

  it.each([46, 47, 48])("retains existing tail DOM when appending to %i messages", (count) => {
    const messages = makeTextMessages(count + 1);
    const initialMessages = messages.slice(0, count);
    const harness = renderVirtualizedHarness({
      clientHeight: 10_000,
      messages: initialMessages,
      scrollHeight: () => 10_000,
    });

    try {
      const visibleTail = initialMessages.slice(-6).map((message) => ({
        id: message.id,
        node: screen.getByText(message.id),
      }));
      harness.rerenderWithMessages(messages);
      for (const { id, node } of visibleTail) {
        expect(screen.getByText(id), `existing card ${id} must not remount`).toBe(node);
        expect(node.isConnected).toBe(true);
      }
      expect(screen.getByText(`message-${count + 1}`)).toBeInTheDocument();
    } finally {
      harness.unmount();
      harness.restore();
    }
  });

  it("keeps real mounted heights through a same-height text update before observer delivery", () => {
    const messages = makeTextMessages(24);
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = {
      current: null,
    };
    const heightsBeforePageMeasurement: Array<number | null> = [];
    let recordMeasurements = false;
    function ObservedCard({ message }: { message: Message }) {
      useLayoutEffect(() => {
        if (recordMeasurements && message.id === "message-24") {
          // Descendant layout runs before the containing band's measurement.
          // Inspect the actual cache through the handle, not a final settled
          // snapshot that could hide a provisional estimate in between.
          heightsBeforePageMeasurement.push(
            virtualizerHandleRef.current!.getLayoutSnapshot()
              .messages.find((item) => item.messageId === message.id)!
              .measuredPageHeightPx,
          );
        }
      }, [message]);
      return <article className="message-card">{message.id}</article>;
    }
    const harness = renderVirtualizedHarness({
      clientHeight: 10_000,
      messages,
      scrollHeight: () => 10_000,
      slotHeight: () => 80,
      renderMessageCard: (message) => <ObservedCard message={message} />,
      virtualizerHandleRef,
    });

    try {
      const before = virtualizerHandleRef.current!.getLayoutSnapshot();
      expect(before.messages.every((message) => message.measuredPageHeightPx !== null)).toBe(true);
      recordMeasurements = true;
      harness.rerenderWithMessages(messages.map((message, index) =>
        index === 23 && message.type === "text"
          ? { ...message, text: `${message.text} another streamed word` }
          : message,
      ));
      // No ResizeObserver callback or animation frame has been delivered.
      // A content update must not replace this real band with an estimate.
      const after = virtualizerHandleRef.current!.getLayoutSnapshot();
      expect(heightsBeforePageMeasurement).toEqual([724]);
      expect(after.messages.map((message) => message.measuredPageHeightPx)).toEqual(
        before.messages.map((message) => message.measuredPageHeightPx),
      );
      expect(after.estimatedTotalHeightPx).toBe(before.estimatedTotalHeightPx);
      expect(harness.scrollTop).toBe(0);
    } finally {
      harness.unmount();
      harness.restore();
    }
  });

  it("adopts equal hydrated references in unmeasured page estimates", () => {
    const messages = makeTextMessages(240);
    const retiredTextRead = vi.fn(() => "Unmeasured long table text");
    messages[160] = {
      ...messages[160]!,
      get text() { return retiredTextRead(); },
    } as Message;
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = { current: null };
    const harness = renderVirtualizedHarness({
      messages,
      manualAnimationFrames: true,
      virtualizerHandleRef,
    });
    try {
      const before = virtualizerHandleRef.current!.getLayoutSnapshot();
      expect(before.messages[160]!.measuredPageHeightPx).toBeNull();
      const hydrated = messages.map((message) => ({ ...message }));
      retiredTextRead.mockClear();
      harness.rerenderWithMessages(hydrated);
      expect(retiredTextRead).toHaveBeenCalled();
      const after = virtualizerHandleRef.current!.getLayoutSnapshot();
      expect(after.messages[160]!.measuredPageHeightPx).toBeNull();
      expect(after.estimatedTotalHeightPx).toBe(before.estimatedTotalHeightPx);

      retiredTextRead.mockClear();
      harness.rerenderWithMessages(hydrated.map((message, index) =>
        index === 239 && message.type === "text"
          ? { ...message, text: `${message.text} streamed word` }
          : message,
      ));
      expect(retiredTextRead).not.toHaveBeenCalled();
    } finally {
      harness.restore();
    }
  });

  it("invalidates fixture geometry on synchronous DOM changes and viewport changes", () => {
    const harness = renderVirtualizedHarness({
      messages: makeTextMessages(8), committedDomGeometry: true,
      manualAnimationFrames: true, clientHeight: 100,
    });
    try {
      const before = harness.capturePaint();
      expect(harness.capturePaint().height).toBe(before.height);
      const card = harness.container.querySelector<HTMLElement>("[data-fixture-height]")!;
      card.dataset.fixtureHeight = "180";
      // No MutationObserver microtask has run: takeRecords must invalidate
      // before the very next rect/scroll read, just like browser layout.
      expect(harness.capturePaint().height).toBe(before.height + 100);
      card.dataset.fixtureHeight = "80";
      expect(harness.capturePaint().height).toBe(before.height);
      harness.rerenderWithMessages([]);
      expect(harness.capturePaint().height).toBe(100);
      harness.setClientHeight(200);
      expect(harness.capturePaint().height).toBe(200);
    } finally { harness.restore(); }
  });

  it.each(["detached", "bottom"] as const)(
    "keeps a measured tall offscreen page when unchanged messages are rehydrated (%s)",
    (position) => {
      vi.useFakeTimers();
      const messages = makeTextMessages(240);
      const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = {
        current: null,
      };
      // Model the geometry of a tall table followed by ordinary text. This
      // isolates measurement identity; it does not simulate browser table layout.
      const harness = renderVirtualizedHarness({
        messages,
        clientHeight: 500,
        slotHeight: (message) => message.id === "message-1" ? 4_000 : 80,
        committedDomGeometry: true,
        manualAnimationFrames: true,
        virtualizerHandleRef,
      });
      try {
        const measuredTablePageHeight = virtualizerHandleRef.current!
          .getLayoutSnapshot().messages[0]!.measuredPageHeightPx;
        expect(measuredTablePageHeight).toBeGreaterThan(4_000);
        act(() => {
          notifyMessageStackUserScrollIntent(harness.scrollNode, {
            direction: "down", scrollKind: "incremental", viewportCanMove: true,
          });
          // Move beyond both the viewport reserve and idle page hysteresis;
          // merely hiding a page does not necessarily evict its DOM band.
          harness.setScrollTop(16_000);
          fireEvent.scroll(harness.scrollNode);
        });
        // These timer callbacks and the controlled frames are synchronous.
        // Do not leave an async act continuation alive if the runner times out:
        // it can otherwise mutate globals belonging to the following fixture.
        act(() => { vi.advanceTimersByTime(VIRTUALIZED_USER_SCROLL_ADJUSTMENT_COOLDOWN_MS + 1); });
        harness.advanceAnimationFrame();
        expect(harness.container.querySelector(
          '.virtualized-message-slot[data-message-id="message-1"]',
        )).toBeNull();
        expect(virtualizerHandleRef.current!.getLayoutSnapshot()
          .messages[0]!.measuredPageHeightPx).toBe(measuredTablePageHeight);

        if (position === "bottom") {
          act(() => {
            harness.scrollNode.scrollTop = harness.scrollNode.scrollHeight - 500;
            notifyMessageStackScrollWrite(harness.scrollNode, { scrollKind: "bottom_pin" });
          });
          harness.advanceAnimationFrame();
        }
        const before = harness.capturePaint();
        harness.rerenderWithMessages(messages.map((message) => ({ ...message })));
        const after = harness.capturePaint();
        expect(virtualizerHandleRef.current!.getLayoutSnapshot()
          .messages[0]!.measuredPageHeightPx).toBe(measuredTablePageHeight);
        expect(after.visible.map(({ id, top }) => ({ id, top })))
          .toEqual(before.visible.map(({ id, top }) => ({ id, top })));
        // Check the immediate geometry, not only a later bottom correction.
        expect(after.bottomGap).toBe(before.bottomGap);
      } finally {
        harness.restore();
      }
    },
  );

  it("releases same-key measurements across pinned expansion, replacement, and eviction", async () => {
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = {
      current: null,
    };
    const initialMessages = makeTextMessages(16).map((message) => ({
      ...message,
      text: `${message.id} ${"expanded output ".repeat(40)}`,
    }));
    const expansionMessage = makeTextMessages(17)[16]!;
    const expandedMessages = [
      ...initialMessages,
      {
        ...expansionMessage,
        text: `${expansionMessage.id} ${"expanded output ".repeat(40)}`,
      },
    ];
    const replacementMessages = initialMessages.map((message) => ({
      ...message,
      text: message.id,
    }));
    const tailReplacementMessages = expandedMessages.map((message) => ({
      ...message,
      text: message.id,
    }));
    const harness = renderVirtualizedHarness({
      messages: initialMessages,
      preferInitialEstimatedBottomViewport: true,
      slotHeight: (message) =>
        message.type === "text" && message.text.length > 100 ? 320 : 48,
      virtualizerHandleRef,
    });

    try {
      await waitFor(() => {
        const snapshot = virtualizerHandleRef.current?.getLayoutSnapshot();
        expect(snapshot).toBeDefined();
        expect(
          snapshot?.messages.every(
            (message) => message.measuredPageHeightPx !== null,
          ),
        ).toBe(true);
      });
      act(() => {
        harness.rerenderWithMessages(expandedMessages);
      });
      const expandedHeight =
        virtualizerHandleRef.current!.getLayoutSnapshot()
          .estimatedTotalHeightPx;

      act(() => {
        harness.rerenderWithMessages(tailReplacementMessages);
      });
      const replacementSnapshot =
        virtualizerHandleRef.current!.getLayoutSnapshot();
      expect(
        replacementSnapshot.messages.every(
          (message) =>
            message.measuredPageHeightPx === null ||
            message.measuredPageHeightPx < 1_000,
        ),
        "replacement may remeasure mounted pages immediately, but no page may retain the expanded height",
      ).toBe(true);
      expect(replacementSnapshot.estimatedTotalHeightPx).toBeLessThan(
        expandedHeight,
      );

      act(() => {
        harness.rerenderWithMessages(replacementMessages);
      });
      const evictionSnapshot =
        virtualizerHandleRef.current!.getLayoutSnapshot();
      expect(evictionSnapshot.messageCount).toBe(16);
      expect(evictionSnapshot.estimatedTotalHeightPx).toBeLessThanOrEqual(
        replacementSnapshot.estimatedTotalHeightPx,
      );
    } finally {
      harness.restore();
    }
  });

  it.each([
    { delivery: "during scrolling" },
    { delivery: "during continued input", keepScrolling: true },
    { delivery: "after scrolling stops", idle: true },
    { delivery: "after opening an empty pane and stopping", empty: true, idle: true },
    { delivery: "at the loaded edge during scrolling", edge: true },
    { delivery: "at the loaded edge after scrolling stops", edge: true, idle: true },
    { delivery: "after an empty pane loads and scrolls to the edge", empty: true, edge: true, idle: true },
    { delivery: "in two pages before a live reply", empty: true, edge: true, idle: true, secondPage: true },
    { delivery: "during motion with a full older page already loaded", fullPageLoaded: true },
    { delivery: "before a wheel step racing the pending correction", fullPageLoaded: true, lateWheel: true },
    { delivery: "before another wheel step with a full page loaded", fullPageLoaded: true, keepScrolling: true },
    { delivery: "at rest with a full older page already loaded", fullPageLoaded: true, idle: true },
  ])(
    "holds the same text when older history arrives $delivery",
    async ({ empty, idle, edge, keepScrolling, secondPage, fullPageLoaded, lateWheel }) => {
      vi.useFakeTimers();
      // With a full page already loaded the old scrollTop still lands inside
      // the conversation when the prefix shrinks. Compaction must use the
      // corrected viewport even when the browser wouldn't clamp scrollTop.
      const pageStart = 11;
      const tailStart = pageStart + SESSION_HISTORY_PAGE_MESSAGE_COUNT;
      const end = tailStart + SESSION_TAIL_WINDOW_MESSAGE_COUNT +
        (fullPageLoaded ? SESSION_HISTORY_PAGE_MESSAGE_COUNT : 0);
      const messages = makeTextMessages(end + 1);
      const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = { current: null };
      const harness = renderVirtualizedHarness({
        virtualizerHandleRef,
        messages: empty ? [] : messages.slice(tailStart, end),
        messageStartIndex: empty ? 0 : tailStart,
        clientHeight: secondPage ? 500 : 120,
        clientWidth: 610,
        slotHeight: fullPageLoaded ? () => 100 : (message) => message.author === "you" ? 80 : 60,
        committedDomGeometry: true,
        includeHistoryExtent: true,
        manualAnimationFrames: true,
        tailFollowIntentIsAuthoritative: true,
      });
      try {
        const node = harness.scrollNode;
        if (empty) harness.rerenderWithWindow(messages.slice(tailStart, end), tailStart);
        harness.advanceAnimationFrame();
        act(() => {
          node.scrollTop = node.scrollHeight - node.clientHeight;
          fireEvent.scroll(node);
        });
        harness.advanceAnimationFrame();
        const scrollBy = (deltaY: number) => {
          act(() => {
            fireEvent.wheel(node, { deltaY });
            node.scrollTop += deltaY;
            fireEvent.scroll(node);
          });
          harness.advanceAnimationFrame();
        };
        if (edge || fullPageLoaded) {
          // Approach the loaded edge, then send one more upward wheel step.
          const start = virtualizerHandleRef.current!.getLayoutSnapshot().messages[0]!.estimatedTopPx;
          scrollBy(start + 64 - node.scrollTop);
          scrollBy(edge ? -112 : -48);
        } else {
          scrollBy(-56);
        }
        const settle = async () => {
          await act(async () => { await vi.advanceTimersByTimeAsync(500); });
          harness.advanceAnimationFrame();
        };
        if (idle) await settle();

        let anchor = harness.capturePaint().visible[0]!;
        expect(anchor).toBeDefined();
        if (edge || fullPageLoaded) {
          expect(anchor.id).toBe(messages[tailStart].id);
          expect(anchor.top).toBe(0);
        }
        const expectSameText = () => {
          const first = harness.capturePaint().visible[0];
          expect(first?.id).toBe(anchor.id);
          expect(first?.top).toBeCloseTo(anchor.top, 5);
        };
        harness.rerenderWithWindow(messages.slice(pageStart, end), pageStart);
        expectSameText();
        harness.advanceAnimationFrame();
        expectSameText();
        if (keepScrolling) {
          // The estimate above the loaded rows still needs to be reconciled.
          // A second wheel step now owns the visible position.
          scrollBy(-96);
          const moved = harness.capturePaint().visible[0]!;
          expect(moved.id).not.toBe(anchor.id);
          anchor = moved;
        }
        if (lateWheel) {
          // Deliver a wheel step in the same batch as the deferred estimate.
          // Stay inside the row so only this input should change its offset.
          const deltaY = 32;
          act(() => {
            vi.advanceTimersByTime(500);
            fireEvent.wheel(node, { deltaY });
            node.scrollTop += deltaY;
            fireEvent.scroll(node);
          });
          anchor = { ...anchor, top: anchor.top - deltaY };
          expectSameText();
        }
        await settle();
        expectSameText();
        if (secondPage) {
          harness.rerenderWithWindow(messages.slice(0, end), 0);
          expectSameText();
          await settle();
          expectSameText();
        }
        harness.rerenderWithMessages(messages.slice(secondPage ? 0 : pageStart));
        expectSameText();
        await settle();
        expectSameText();
      } finally {
        harness.restore();
      }
    },
  );

  it.each([680, 600])("keeps a tall reader mounted while prepending a shorter page at %s", (top) => {
    const messages = makeTextMessages(9);
    const harness = renderVirtualizedHarness({
      messages: messages.slice(8), clientHeight: 200,
      committedDomGeometry: true, manualAnimationFrames: true,
      slotHeight: (message) => message.id === "message-9" ? 1_000 : 8,
    });
    try {
      act(() => {
        harness.setScrollTop(680);
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "position_restore",
          adoptedAnchor: { messageId: "message-9", viewportOffsetPx: -680 },
        });
      });
      fireEvent.scroll(harness.scrollNode);
      harness.setScrollTop(top);
      const reader = harness.capturePaint().visible[0]!;
      harness.scrollWrites.length = 0;
      harness.rerenderWithMessages(messages);
      expect.soft(harness.scrollTop).toBe(top + 160);
      harness.advanceAnimationFrame();
      expect(harness.capturePaint().visible[0]).toMatchObject({ id: reader.id, top: reader.top });
      expect(harness.scrollWrites.every((value) => value === top + 160)).toBe(true);
    } finally {
      harness.restore();
    }
  });

  it("keeps following new output at the bottom through a history prepend", () => {
    vi.useFakeTimers();
    const messages = makeTextMessages(25);
    const harness = renderVirtualizedHarness({
      messages: messages.slice(16, 24),
      messageStartIndex: 16,
      committedDomGeometry: true,
      includeHistoryExtent: true,
      manualAnimationFrames: true,
      tailFollowIntent: true,
      tailFollowIntentIsAuthoritative: true,
      modelPaneActivation: true,
    });
    try {
      harness.advanceAnimationFrame();
      expect(harness.capturePaint().bottomGap).toBe(0);
      harness.rerenderWithWindow(messages.slice(8, 24), 8);
      harness.advanceAnimationFrame();
      expect(harness.capturePaint().bottomGap).toBe(0);
      harness.rerenderWithMessages(messages.slice(8));
      harness.advanceAnimationFrame();
      const paint = harness.capturePaint();
      expect(paint.visible[paint.visible.length - 1]?.id).toBe(messages[messages.length - 1].id);
      expect(paint.bottomGap).toBe(0);
    } finally {
      harness.restore();
    }
  });

  it("preserves scroll position when older messages are prepended to an initial tail window", async () => {
    const messages = makeTextMessages(600);
    const tailMessages = messages.slice(-20);
    const tailFirstMessageNumber = messages.length - tailMessages.length + 1;
    const afterLastTailMessageNumber = messages.length + 1;
    const clientHeight = 500;
    const clientWidth = 1000;
    const messageNumber = (message: Message) =>
      Number(message.id.replace("message-", ""));
    const actualHeightForMessageNumber = (number: number) =>
      number <= 500 ? 132 : 96;
    const actualOffsetBeforeMessage = (firstNumber: number, number: number) => {
      let offset = 0;
      for (let current = firstNumber; current < number; current += 1) {
        offset +=
          actualHeightForMessageNumber(current) + VIRTUALIZED_MESSAGE_GAP_PX;
      }
      return offset;
    };
    const actualRangeHeight = (
      firstNumber: number,
      afterLastNumber: number,
    ) => {
      if (firstNumber >= afterLastNumber) {
        return 0;
      }
      return (
        actualOffsetBeforeMessage(firstNumber, afterLastNumber) -
        VIRTUALIZED_MESSAGE_GAP_PX
      );
    };
    const wheelDeltaPx = 80;
    const scrollHeightFromMountedDom = () => {
      const list = document.querySelector<HTMLElement>(
        ".virtualized-message-list",
      );
      if (!list) {
        return actualRangeHeight(
          tailFirstMessageNumber,
          afterLastTailMessageNumber,
        );
      }

      let height = 0;
      Array.from(list.children).forEach((child) => {
        const element = child as HTMLElement;
        if (element.classList.contains("virtualized-message-spacer")) {
          height += Number.parseFloat(element.style.height || "0") || 0;
          return;
        }
        if (!element.classList.contains("virtualized-message-page")) {
          return;
        }

        const slotNodes = Array.from(
          element.querySelectorAll<HTMLElement>(".virtualized-message-slot"),
        );
        slotNodes.forEach((slot, index) => {
          const number = Number(
            slot.dataset.messageId?.replace("message-", ""),
          );
          height += actualHeightForMessageNumber(number);
          if (index < slotNodes.length - 1) {
            height += VIRTUALIZED_MESSAGE_GAP_PX;
          }
        });
        const pageGap = element.querySelector<HTMLElement>(
          ".virtualized-message-page-gap",
        );
        height += Number.parseFloat(pageGap?.style.height || "0") || 0;
      });
      return height;
    };
    const tailBottomScrollTop =
      actualRangeHeight(tailFirstMessageNumber, afterLastTailMessageNumber) -
      clientHeight;
    const harness = renderVirtualizedHarness({
      clientHeight,
      clientWidth,
      initialScrollTop: tailBottomScrollTop,
      messages: tailMessages,
      scrollHeight: scrollHeightFromMountedDom,
      slotRect: (message, messageIndex, scrollTop) => {
        const number = messageNumber(message);
        const firstNumber = number - messageIndex;
        return {
          height: actualHeightForMessageNumber(number),
          top: actualOffsetBeforeMessage(firstNumber, number) - scrollTop,
        };
      },
    });

    try {
      await waitFor(() => {
        expect(screen.getByText("message-600")).toBeInTheDocument();
      });
      const message600Slot = () =>
        harness.container.querySelector<HTMLElement>(
          '[data-message-id="message-600"]',
        );
      vi.useFakeTimers();

      act(() => {
        fireEvent.wheel(harness.scrollNode, { deltaY: -wheelDeltaPx });
        harness.setScrollTop(tailBottomScrollTop - wheelDeltaPx);
        fireEvent.scroll(harness.scrollNode);
      });
      const message600OffsetBeforePrepend =
        message600Slot()?.getBoundingClientRect().top;
      expect(message600OffsetBeforePrepend).toBeGreaterThan(0);
      const hydratedMessages: Message[] = [
        ...messages,
        {
          author: "assistant",
          id: "message-601",
          text: "Message 601",
          timestamp: "10:601",
          type: "text",
        },
      ];
      const hydrationScrollWriteStart = harness.scrollWrites.length;

      act(() => {
        harness.rerenderWithMessages(hydratedMessages);
      });

      const message600AfterPrepend = message600Slot();
      expect(message600AfterPrepend).not.toBeNull();
      expect(message600AfterPrepend!.getBoundingClientRect().top).toBe(
        message600OffsetBeforePrepend,
      );
      const hydrationScrollWrites = harness.scrollWrites.slice(
        hydrationScrollWriteStart,
      );
      expect(hydrationScrollWrites.length).toBeGreaterThan(0);
      expect(hydrationScrollWrites).not.toContain(
        tailBottomScrollTop - wheelDeltaPx,
      );
      expect(
        hydrationScrollWrites.every(
          (scrollTop) => Math.abs(scrollTop - harness.scrollTop) < 1,
        ),
      ).toBe(true);
      expect(screen.queryByText("message-1")).not.toBeInTheDocument();

      const message600OffsetBeforeMeasurementSettle =
        message600Slot()?.getBoundingClientRect().top;
      await act(async () => {
        for (const [element, callback] of harness.resizeCallbacks) {
          if (!element.isConnected) {
            continue;
          }
          callback(
            [] as unknown as ResizeObserverEntry[],
            {} as ResizeObserver,
          );
        }
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(message600Slot()?.getBoundingClientRect().top).toBe(
        message600OffsetBeforeMeasurementSettle,
      );

      const message600OffsetBeforeSecondWheel =
        message600Slot()?.getBoundingClientRect().top;
      expect(message600OffsetBeforeSecondWheel).toBeGreaterThan(0);
      act(() => {
        fireEvent.wheel(harness.scrollNode, { deltaY: -wheelDeltaPx });
        harness.setScrollTop(harness.scrollTop - wheelDeltaPx);
        fireEvent.scroll(harness.scrollNode);
      });

      const message600AfterSecondWheel = message600Slot();
      expect(message600AfterSecondWheel).not.toBeNull();
      expect(message600AfterSecondWheel!.getBoundingClientRect().top).toBe(
        message600OffsetBeforeSecondWheel! + wheelDeltaPx,
      );

      const message600OffsetBeforeIdleCompaction =
        message600Slot()?.getBoundingClientRect().top;
      expect(message600OffsetBeforeIdleCompaction).toBeGreaterThan(0);
      await advanceIdleMountedRangeCompaction();

      const message600AfterIdleCompaction = message600Slot();
      expect(message600AfterIdleCompaction).not.toBeNull();
      expect(message600AfterIdleCompaction!.getBoundingClientRect().top).toBe(
        message600OffsetBeforeIdleCompaction,
      );
    } finally {
      harness.restore();
    }
  });

  it("keeps the first upward wheel from a tail bottom near the hydrated bottom when hydrate also appends", async () => {
    // Twenty tail rows plus a multi-page hydrated prefix are sufficient to
    // exercise the anchor correction. A 600-row fixture made this focused
    // interaction test spend most of its budget building irrelevant layout.
    const messages = makeTextMessages(200);
    const tailMessages = messages.slice(-20);
    const tailFirstMessageNumber = messages.length - tailMessages.length + 1;
    const afterLastTailMessageNumber = messages.length + 1;
    const clientHeight = 500;
    const clientWidth = 1000;
    const messageNumber = (message: Message) =>
      Number(message.id.replace("message-", ""));
    const estimatedHeightForMessageNumber = (number: number) =>
      estimateConversationMessageHeight(
        messages[number - 1] ?? {
          author: "assistant",
          id: `message-${number}`,
          text: `Message ${number}`,
          timestamp: `10:${number}`,
          type: "text",
        },
        {
          availableWidthPx: clientWidth,
        },
      );
    const estimatedOffsetBeforeMessage = (
      firstNumber: number,
      number: number,
    ) => {
      let offset = 0;
      for (let current = firstNumber; current < number; current += 1) {
        offset +=
          estimatedHeightForMessageNumber(current) + VIRTUALIZED_MESSAGE_GAP_PX;
      }
      return offset;
    };
    const estimatedRangeHeight = (
      firstNumber: number,
      afterLastNumber: number,
    ) => {
      if (firstNumber >= afterLastNumber) {
        return 0;
      }
      return (
        estimatedOffsetBeforeMessage(firstNumber, afterLastNumber) -
        VIRTUALIZED_MESSAGE_GAP_PX
      );
    };
    const tailBottomScrollTop =
      estimatedRangeHeight(tailFirstMessageNumber, afterLastTailMessageNumber) -
      clientHeight;
    const wheelDeltaY = -120;
    const harness = renderVirtualizedHarness({
      clientHeight,
      clientWidth,
      initialScrollTop: tailBottomScrollTop,
      messages: tailMessages,
      slotRect: (message, messageIndex, scrollTop) => {
        const number = messageNumber(message);
        const firstNumber = number - messageIndex;
        return {
          height: estimatedHeightForMessageNumber(number),
          top: estimatedOffsetBeforeMessage(firstNumber, number) - scrollTop,
        };
      },
    });

    try {
      await waitFor(() => {
        expect(
          screen.getByText(`message-${messages.length}`),
        ).toBeInTheDocument();
      });

      act(() => {
        harness.scrollNode.dispatchEvent(
          new window.WheelEvent("wheel", {
            bubbles: true,
            deltaY: wheelDeltaY,
          }),
        );
      });
      act(() => {
        harness.rerenderWithMessages([
          ...messages,
          {
            author: "assistant",
            id: `message-${messages.length + 1}`,
            text: `Message ${messages.length + 1}`,
            timestamp: `10:${messages.length + 1}`,
            type: "text",
          },
        ]);
      });

      await waitFor(() => {
        expect(harness.scrollTop).toBeGreaterThan(tailBottomScrollTop + 10_000);
      });
    } finally {
      harness.restore();
    }
  });

  it("keeps a top boundary seek at the real top when a tail window hydrates", async () => {
    const messages = makeTextMessages(600);
    const harness = renderVirtualizedHarness({
      initialScrollTop: 0,
      messages: messages.slice(-20),
    });

    try {
      await waitFor(() => {
        expect(screen.getByText("message-600")).toBeInTheDocument();
      });
      expect(screen.queryByText("message-1")).not.toBeInTheDocument();

      act(() => {
        harness.scrollNode.scrollTop = 0;
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "seek",
          scrollSource: "user",
        });
      });
      act(() => {
        harness.rerenderWithMessages(messages);
      });

      await waitFor(() => {
        expect(screen.getByText("message-1")).toBeInTheDocument();
      });
      expect(harness.scrollTop).toBe(0);
      expect(screen.queryByText("message-600")).not.toBeInTheDocument();
    } finally {
      harness.restore();
    }
  });

  it("exposes a DOM-backed viewport snapshot through the handle", async () => {
    const messages = makeTextMessages(48);
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = {
      current: null,
    };
    const harness = renderVirtualizedHarness({
      clientHeight: 300,
      clientWidth: 640,
      initialScrollTop: 950,
      messages,
      scrollHeight: () => 1_200,
      virtualizerHandleRef,
    });

    try {
      await waitFor(() => {
        expect(virtualizerHandleRef.current).not.toBeNull();
      });

      expect(virtualizerHandleRef.current!.getViewportSnapshot()).toMatchObject(
        {
          estimatedTotalHeightPx: 1_200,
          messageCount: messages.length,
          sessionId: "session-a",
          viewportHeightPx: 300,
          viewportTopPx: 900,
          viewportWidthPx: 640,
        },
      );

      harness.setScrollTop(450);

      expect(virtualizerHandleRef.current!.getViewportSnapshot()).toMatchObject(
        {
          estimatedTotalHeightPx: 1_200,
          viewportTopPx: 450,
        },
      );
    } finally {
      harness.restore();
    }
  });

  it("adopts visible page measurements before the deferred layout timer", async () => {
    vi.useFakeTimers();
    const messages = makeTextMessages(8);
    const measuredSlotHeight = 720;
    const measuredPageHeight =
      messages.length * measuredSlotHeight +
      (messages.length - 1) * VIRTUALIZED_MESSAGE_GAP_PX;
    const estimatedPageHeight = messages.reduce(
      (total, message, index) =>
        total +
        estimateConversationMessageHeight(message, { availableWidthPx: 1000 }) +
        (index < messages.length - 1 ? VIRTUALIZED_MESSAGE_GAP_PX : 0),
      0,
    );
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = {
      current: null,
    };
    const harness = renderVirtualizedHarness({
      messages,
      slotHeight: () => measuredSlotHeight,
      virtualizerHandleRef,
    });

    try {
      expect(measuredPageHeight).toBeGreaterThan(estimatedPageHeight * 3);
      expect(virtualizerHandleRef.current).not.toBeNull();
      expect(
        virtualizerHandleRef.current!.getLayoutSnapshot()
          .estimatedTotalHeightPx,
      ).toBe(measuredPageHeight);
    } finally {
      harness.restore();
    }
  });

  it("preserves a detached anchor across sequential and batched page measurements before native scroll", async () => {
    const messages = makeTextMessages(24);
    let firstPageSlotHeight = 80;
    let secondPageSlotHeight = 80;
    const harness = renderVirtualizedHarness({
      clientHeight: 300,
      initialScrollTop: 1_480,
      messages,
      slotHeight: (message) => {
        const messageNumber = Number(message.id.replace("message-", ""));
        if (messageNumber <= 8) {
          return firstPageSlotHeight;
        }
        return messageNumber <= 16 ? secondPageSlotHeight : 80;
      },
    });

    try {
      const anchorSlot = await waitFor(() => {
        const slot = document.querySelector<HTMLElement>(
          '.virtualized-message-slot[data-message-id="message-17"]',
        );
        expect(slot).not.toBeNull();
        return slot!;
      });
      const firstPage = document
        .querySelector<HTMLElement>(
          '.virtualized-message-slot[data-message-id="message-1"]',
        )
        ?.closest<HTMLElement>(".virtualized-message-page");
      const secondPage = document
        .querySelector<HTMLElement>(
          '.virtualized-message-slot[data-message-id="message-9"]',
        )
        ?.closest<HTMLElement>(".virtualized-message-page");
      expect(firstPage).not.toBeNull();
      expect(secondPage).not.toBeNull();
      const firstPageResize = harness.resizeCallbacks.get(firstPage!);
      const secondPageResize = harness.resizeCallbacks.get(secondPage!);
      expect(firstPageResize).toBeDefined();
      expect(secondPageResize).toBeDefined();

      harness.setScrollTop(1_480);
      act(() => {
        notifyMessageStackUserScrollIntent(harness.scrollNode, {
          direction: "up",
          scrollKind: "incremental",
          viewportCanMove: true,
        });
        fireEvent.scroll(harness.scrollNode);
      });
      const anchorTop = anchorSlot.getBoundingClientRect().top;

      await act(async () => {
        firstPageSlotHeight = 90;
        firstPageResize!(
          [] as unknown as ResizeObserverEntry[],
          {} as ResizeObserver,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(anchorSlot.getBoundingClientRect().top).toBe(anchorTop);
      expect(harness.scrollTop).toBe(1_560);

      await act(async () => {
        secondPageSlotHeight = 85;
        secondPageResize!(
          [] as unknown as ResizeObserverEntry[],
          {} as ResizeObserver,
        );
        await Promise.resolve();
        await Promise.resolve();
      });

      expect(anchorSlot.getBoundingClientRect().top).toBe(anchorTop);
      expect(harness.scrollTop).toBe(1_600);

      await act(async () => {
        firstPageSlotHeight = 95;
        secondPageSlotHeight = 90;
        firstPageResize!(
          [] as unknown as ResizeObserverEntry[],
          {} as ResizeObserver,
        );
        secondPageResize!(
          [] as unknown as ResizeObserverEntry[],
          {} as ResizeObserver,
        );
        await Promise.resolve();
        await Promise.resolve();
      });

      expect(anchorSlot.getBoundingClientRect().top).toBe(anchorTop);
      expect(harness.scrollTop).toBe(1_680);
    } finally {
      harness.restore();
    }
  });

  it("adopts physically visible adjacent page measurements before the deferred layout timer", async () => {
    vi.useFakeTimers();
    const messages = makeTextMessages(16);
    const firstPageMessages = messages.slice(0, 8);
    const measuredFirstPageSlotHeight = 720;
    const measuredSecondPageSlotHeight = 80;
    const measuredFirstPageHeight =
      firstPageMessages.length * measuredFirstPageSlotHeight +
      firstPageMessages.length * VIRTUALIZED_MESSAGE_GAP_PX;
    const measuredSecondPageHeight =
      (messages.length - firstPageMessages.length) *
        measuredSecondPageSlotHeight +
      (messages.length - firstPageMessages.length - 1) *
        VIRTUALIZED_MESSAGE_GAP_PX;
    const estimatedFirstPageHeight = firstPageMessages.reduce(
      (total, message) =>
        total +
        estimateConversationMessageHeight(message, { availableWidthPx: 1000 }) +
        VIRTUALIZED_MESSAGE_GAP_PX,
      0,
    );
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = {
      current: null,
    };
    const harness = renderVirtualizedHarness({
      clientHeight: 360,
      initialScrollTop: estimatedFirstPageHeight,
      messages,
      slotHeight: (message) => {
        const messageNumber = Number.parseInt(
          message.id.replace("message-", ""),
          10,
        );
        return messageNumber <= 8
          ? measuredFirstPageSlotHeight
          : measuredSecondPageSlotHeight;
      },
      virtualizerHandleRef,
    });

    try {
      expect(measuredFirstPageHeight).toBeGreaterThan(
        estimatedFirstPageHeight * 3,
      );
      expect(virtualizerHandleRef.current).not.toBeNull();
      const snapshot = virtualizerHandleRef.current!.getLayoutSnapshot();
      expect(snapshot.visiblePageRange.startIndex).toBe(0);
      expect(snapshot.estimatedTotalHeightPx).toBe(
        measuredFirstPageHeight + measuredSecondPageHeight,
      );
    } finally {
      harness.restore();
    }
  });

  it("retains an extra below-viewport page band for collapsing tall messages", async () => {
    const messages = makeTextMessages(160);
    const measuredSlotHeight = 100;
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = {
      current: null,
    };
    const harness = renderVirtualizedHarness({
      clientHeight: 500,
      messages,
      scrollHeight: () =>
        buildVirtualizedMessageLayout(messages.map(() => measuredSlotHeight))
          .totalHeight,
      slotHeight: () => measuredSlotHeight,
      virtualizerHandleRef,
    });

    try {
      await waitFor(() => {
        expect(virtualizerHandleRef.current).not.toBeNull();
      });
      act(() => {
        harness.setScrollTop(3_800);
        fireEvent.wheel(harness.scrollNode, { deltaY: -2_000 });
        fireEvent.scroll(harness.scrollNode);
      });
      await waitFor(() => {
        expect(
          virtualizerHandleRef.current!.getLayoutSnapshot().mountedPageRange
            .endIndex,
        ).toBe(10);
      });
      expect(screen.getByText("message-80")).toBeInTheDocument();
      expect(screen.queryByText("message-81")).not.toBeInTheDocument();
    } finally {
      harness.restore();
    }
  });

  it("keeps viewport content mounted when a live tail replacement shrinks the resident window", async () => {
    const messages = makeTextMessages(320);
    const estimatedLayout = buildVirtualizedMessageLayout(
      messages.map((message) =>
        estimateConversationMessageHeight(message, {
          availableWidthPx: 1000,
        }),
      ),
    );
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = {
      current: null,
    };
    const harness = renderVirtualizedHarness({
      initialScrollTop: estimatedLayout.totalHeight - 500,
      messages,
      virtualizerHandleRef,
    });
    const expectViewportCoverage = () => {
      const snapshot = virtualizerHandleRef.current?.getLayoutSnapshot();
      expect(snapshot).toBeDefined();
      expect(snapshot!.mountedPageRange.startIndex).toBeLessThanOrEqual(
        snapshot!.visiblePageRange.startIndex,
      );
      expect(snapshot!.mountedPageRange.endIndex).toBeGreaterThanOrEqual(
        snapshot!.visiblePageRange.endIndex,
      );
      expect(
        harness.container.querySelectorAll(".virtualized-message-page"),
      ).not.toHaveLength(0);
      expect(
        harness.container.querySelector(".virtualized-message-slot"),
      ).not.toBeNull();
      expect(
        harness.container.querySelector(".virtualized-message-list")
          ?.textContent,
      ).not.toBe("");
    };

    try {
      await waitFor(() => {
        const snapshot = virtualizerHandleRef.current?.getLayoutSnapshot();
        expect(snapshot?.mountedPageRange.startIndex).toBeGreaterThan(8);
        expectViewportCoverage();
      });

      vi.useFakeTimers();
      act(() => {
        fireEvent.wheel(harness.scrollNode, { deltaY: -48 });
      });

      const appendedMessages = makeTextMessages(321);
      act(() => {
        harness.rerenderWithMessages(appendedMessages);
      });
      expectViewportCoverage();

      const replacementTail = appendedMessages.slice(-64);
      act(() => {
        harness.rerenderWithMessages(replacementTail);
      });
      expectViewportCoverage();

      act(() => {
        harness.rerenderWithMessages([
          ...replacementTail,
          makeTextMessages(322)[321]!,
        ]);
      });
      expectViewportCoverage();
    } finally {
      harness.restore();
    }
  });

  it("keeps page measurement observers stable across visible-range-only scroll changes", async () => {
    const messages = makeTextMessages(16);
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = {
      current: null,
    };
    const harness = renderVirtualizedHarness({
      clientHeight: 360,
      messages,
      virtualizerHandleRef,
    });

    try {
      await waitFor(() => {
        expect(virtualizerHandleRef.current).not.toBeNull();
      });
      const initialSnapshot = virtualizerHandleRef.current!.getLayoutSnapshot();
      const initialVisibleStart = initialSnapshot.visiblePageRange.startIndex;
      const observeCountAfterInitialMeasure = harness.resizeObserveCount;

      act(() => {
        harness.setScrollTop(0);
        fireEvent.scroll(harness.scrollNode);
      });

      await waitFor(() => {
        const snapshot = virtualizerHandleRef.current!.getLayoutSnapshot();
        expect(snapshot.visiblePageRange.startIndex).not.toBe(
          initialVisibleStart,
        );
        expect(snapshot.mountedPageRange).toEqual(
          initialSnapshot.mountedPageRange,
        );
      });
      expect(harness.resizeObserveCount).toBe(observeCountAfterInitialMeasure);
    } finally {
      harness.restore();
    }
  });

  it.each(["bottom", "detached"] as const)("does not shrink a measured heavy page to a placeholder on tab return (%s)", async (position) => {
    vi.useFakeTimers();
    const messages = makeTextMessages(48);
    const harness = renderVirtualizedHarness({
      messages,
      committedDomGeometry: true,
      manualAnimationFrames: true,
      modelPaneActivation: true,
      tailFollowIntent: position === "bottom",
      tailFollowIntentIsAuthoritative: true,
      committedSlotHeight: (slot) => slot.dataset.messageId === "message-41"
        ? (slot.querySelector("[data-heavy-placeholder]") ? 1000 : 4400)
        : 80,
      renderMessageCard: (message, preferImmediateRender) => message.id === "message-41"
        ? <DeferredHeavyContent
            estimatedHeight={1000}
            preferImmediateRender={preferImmediateRender}
            placeholder={<div data-heavy-placeholder>Table preview</div>}
          ><article>Full tall table</article></DeferredHeavyContent>
        : <article>{message.id}</article>,
    });
    try {
      act(() => {
        harness.scrollNode.scrollTop = harness.scrollNode.scrollHeight;
        notifyMessageStackScrollWrite(harness.scrollNode, { scrollKind: "bottom_pin" });
        fireEvent.scroll(harness.scrollNode);
      });
      harness.advanceAnimationFrame();
      await advanceIdleMountedRangeCompaction();
      if (position === "detached") {
        act(() => {
          notifyMessageStackUserScrollIntent(harness.scrollNode, {
            direction: "up",
            scrollKind: "incremental",
            viewportCanMove: true,
          });
          harness.scrollNode.scrollTop -= 200;
          fireEvent.scroll(harness.scrollNode);
        });
        await advanceIdleMountedRangeCompaction();
      }
      const before = harness.capturePaint();
      expect(harness.container.querySelector('[data-message-id="message-41"]')).not.toBeNull();
      harness.rerenderActive(false);
      harness.nativeClamps.length = 0;
      harness.rerenderActive(true);
      const after = harness.capturePaint();
      expect(harness.nativeClamps).toEqual([]);
      expect(after.bottomGap).toBe(before.bottomGap);
      expect(after.visible.map(({ id, top }) => ({ id, top }))).toEqual(
        before.visible.map(({ id, top }) => ({ id, top })),
      );
    } finally {
      harness.restore();
    }
  });

  it.each([
    ["bottom", false], ["detached", false],
    ["bottom", true], ["detached", true],
  ] as const)("restores measured previews before pane follow authority (%s, mixed page=%s)", (position, mixedPage) => {
    vi.useFakeTimers();
    const messages = makeTextMessages(48);
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = { current: null };
    const activationContent: { preview: boolean; expanded: boolean; existing: boolean }[] = [];
    const harness = renderVirtualizedHarness({
      messages,
      virtualizerHandleRef,
      committedDomGeometry: true,
      manualAnimationFrames: true,
      modelPaneActivation: true,
      onBeforeActivationRestore: (node) => activationContent.push({
        preview: node.querySelector('[data-message-id="message-41"] [data-heavy-placeholder]') !== null,
        expanded: node.querySelector('[data-full-table="new"]') !== null,
        existing: node.querySelector('[data-full-table="existing"]') !== null,
      }),
      // Establish measurements before choosing FOLLOW or detached ownership.
      tailFollowIntent: false,
      tailFollowIntentIsAuthoritative: true,
      committedSlotHeight: (slot) => slot.querySelector("[data-heavy-placeholder]")
        ? 1000 : slot.querySelector("[data-full-table]") ? 4400 : 80,
      renderMessageCard: (message, preferImmediateRender) =>
        mixedPage && message.id === "message-42"
          ? <DeferredHeavyContentActivationProvider allowActivation>
              <DeferredHeavyContent
                estimatedHeight={1000}
                preferImmediateRender={preferImmediateRender}
                placeholder={<div data-heavy-placeholder>Previously rendered table preview</div>}
              ><article data-full-table="existing">Already rendered tall table</article></DeferredHeavyContent>
            </DeferredHeavyContentActivationProvider>
          : message.type === "text" && message.text === "Deferred table"
          // Isolate an overscan block whose viewport observer has not activated
          // it. Immediate preference bypasses this real deferred-context gate.
          ? <DeferredHeavyContentActivationProvider allowActivation={false}>
              <DeferredHeavyContent
                estimatedHeight={1000}
                preferImmediateRender={preferImmediateRender}
                placeholder={<div data-heavy-placeholder>Table preview</div>}
              ><article data-full-table="new">Full tall table</article></DeferredHeavyContent>
            </DeferredHeavyContentActivationProvider>
          : <article>{message.id}</article>,
    });
    try {
      // A streamed heavy block first appears in mounted overscan during direct
      // scrolling, so it is measured as a preview, never as the full table.
      // Use the tail band: the first page can be evicted by the bottom seek,
      // which would test an absent card instead of placeholder restoration.
      act(() => {
        harness.scrollNode.scrollTop = harness.scrollNode.scrollHeight - 500;
        notifyMessageStackScrollWrite(harness.scrollNode, { scrollKind: "bottom_pin" });
        fireEvent.scroll(harness.scrollNode);
      });
      expect(harness.container.querySelector('[data-message-id="message-41"]')).not.toBeNull();
      // Upward input is consumable at the bottom; a downward wheel there does
      // not claim scroll ownership and cannot suspend eager heavy rendering.
      act(() => fireEvent.wheel(harness.scrollNode, { deltaY: -100 }));
      harness.rerenderWithMessages(messages.map((message, index) =>
        index === 40 ? { ...message, text: "Deferred table" } as Message : message,
      ));
      expect(harness.container.querySelector("[data-heavy-placeholder]")).not.toBeNull();
      expect(virtualizerHandleRef.current!.getLayoutSnapshot()
        .messages[40]!.measuredPageHeightPx).toBe(mixedPage ? 5964 : 1644);
      harness.rerenderWithFollowIntent(position === "bottom");
      act(() => {
        // Native geometry can move before its queued scroll event. Do not
        // issue bottom_pin here: that explicit command ends the scroll gesture
        // and intentionally activates every heavy card before we switch tabs.
        harness.scrollNode.scrollTop = harness.scrollNode.scrollHeight - 500;
      });
      if (position === "detached") {
        act(() => {
          notifyMessageStackUserScrollIntent(harness.scrollNode, {
            direction: "up", scrollKind: "incremental", viewportCanMove: true,
          });
          harness.scrollNode.scrollTop -= 200;
          fireEvent.scroll(harness.scrollNode);
        });
      }
      const before = harness.capturePaint();
      expect(harness.container.querySelector('[data-message-id="message-41"] [data-heavy-placeholder]')).not.toBeNull();
      activationContent.length = 0;
      harness.rerenderActive(false);
      harness.rerenderActive(true);
      const after = harness.capturePaint();
      // Check restoration before the pane's explicit bottom_pin: that command
      // intentionally clears gesture ownership and enables immediate rendering.
      // Requiring a preview after that separate action tests the wrong contract.
      expect(activationContent).toEqual([
        { preview: true, expanded: false, existing: mixedPage },
      ]);
      if (position === "detached") {
        expect(harness.container.querySelector("[data-heavy-placeholder]")).not.toBeNull();
        expect(harness.container.querySelector('[data-full-table="new"]')).toBeNull();
      } else {
        expect(harness.container.querySelector('[data-full-table="new"]')).not.toBeNull();
      }
      if (mixedPage) {
        expect(harness.container.querySelector('[data-full-table="existing"]')).not.toBeNull();
      }
      expect(after.visible.map(({ id, top }) => ({ id, top }))).toEqual(
        before.visible.map(({ id, top }) => ({ id, top })),
      );
      expect(after.bottomGap).toBe(before.bottomGap);
    } finally {
      harness.restore();
    }
  });

  it("updates the heavy-render preference immediately when direct scroll input starts", async () => {
    const messages = makeTextMessages(4);
    const preferImmediateValues: boolean[] = [];
    const harness = renderVirtualizedHarness({
      initialScrollTop: 200,
      messages,
      renderMessageCard: (message, preferImmediateHeavyRender) => {
        preferImmediateValues.push(preferImmediateHeavyRender);
        return <article className="message-card">{message.id}</article>;
      },
      scrollHeight: () => 1_000,
    });

    try {
      await waitFor(() => {
        expect(preferImmediateValues[preferImmediateValues.length - 1]).toBe(
          true,
        );
      });

      act(() => {
        fireEvent.wheel(harness.scrollNode, { deltaY: -48 });
      });

      await waitFor(() => {
        expect(preferImmediateValues[preferImmediateValues.length - 1]).toBe(
          false,
        );
      });
    } finally {
      harness.restore();
    }
  });

  it("marks post-activation measuring during the active commit and cancels it for a user seek", () => {
    const messages = makeTextMessages(4);
    const OriginalResizeObserver = window.ResizeObserver;
    const originalGetBoundingClientRect =
      Element.prototype.getBoundingClientRect;
    const originalRequestAnimationFrame = window.requestAnimationFrame;
    const originalCancelAnimationFrame = window.cancelAnimationFrame;
    const scrollNode = document.createElement("div");
    const rootNode = document.createElement("div");
    document.body.appendChild(rootNode);
    let root: Root | null = createRoot(rootNode);

    Object.defineProperty(scrollNode, "clientHeight", {
      configurable: true,
      get: () => 500,
    });
    Object.defineProperty(scrollNode, "clientWidth", {
      configurable: true,
      get: () => 1000,
    });
    Object.defineProperty(scrollNode, "scrollHeight", {
      configurable: true,
      get: () => 500,
    });
    Object.defineProperty(scrollNode, "scrollTop", {
      configurable: true,
      get: () => 0,
      set: () => {},
    });

    class ResizeObserverMock {
      observe() {}
      disconnect() {}
    }

    window.ResizeObserver =
      ResizeObserverMock as unknown as typeof ResizeObserver;
    const frameScheduler = createConversationFrameScheduler(false);
    window.requestAnimationFrame = frameScheduler.requestAnimationFrame;
    window.cancelAnimationFrame = frameScheduler.cancelAnimationFrame;
    Element.prototype.getBoundingClientRect =
      function getBoundingClientRectMock() {
        const element = this as HTMLElement;
        if (element === scrollNode) {
          return makeDomRect({ height: 500, width: 1000 });
        }
        if (element.classList.contains("virtualized-message-slot")) {
          return makeDomRect({ height: 0, width: 1000 });
        }
        return makeDomRect({ height: 500, width: 1000 });
      };

    const scrollContainerRef = {
      current: scrollNode,
    } as RefObject<HTMLElement | null>;
    const renderList = (isActive: boolean) => (
      <VirtualizedConversationMessageList
        isActive={isActive}
        renderMessageCard={(message) => (
          <article className="message-card">{message.id}</article>
        )}
        sessionId="session-a"
        messages={messages}
        scrollContainerRef={scrollContainerRef}
        onApprovalDecision={() => {}}
        onUserInputSubmit={async () => {}}
        onMcpElicitationSubmit={() => {}}
        onCodexAppRequestSubmit={() => {}}
      />
    );

    try {
      act(() => {
        flushSync(() => {
          root!.render(renderList(false));
        });

        expect(
          rootNode.querySelector(".virtualized-message-list"),
        ).not.toHaveClass("is-measuring-post-activation");
      });

      act(() => {
        flushSync(() => {
          root!.render(renderList(true));
        });

        expect(rootNode.querySelector(".virtualized-message-list")).toHaveClass(
          "is-measuring-post-activation",
        );

        notifyMessageStackScrollWrite(scrollNode, {
          scrollKind: "seek",
          scrollSource: "user",
        });
      });

      expect(
        rootNode.querySelector(".virtualized-message-list"),
      ).not.toHaveClass("is-measuring-post-activation");
    } finally {
      act(() => {
        flushSync(() => {
          root?.unmount();
        });
      });
      root = null;
      rootNode.remove();
      window.ResizeObserver = OriginalResizeObserver;
      window.requestAnimationFrame = originalRequestAnimationFrame;
      window.cancelAnimationFrame = originalCancelAnimationFrame;
      Element.prototype.getBoundingClientRect = originalGetBoundingClientRect;
    }
  });

  it("keeps every scrollbar-drag position mounted without retaining crossed pages", async () => {
    const messages = makeTextMessages(480);
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = {
      current: null,
    };
    const harness = renderVirtualizedHarness({
      clientHeight: 500,
      messages,
      virtualizerHandleRef,
    });

    try {
      await waitFor(() => {
        expect(virtualizerHandleRef.current).not.toBeNull();
      });

      const layoutMessages =
        virtualizerHandleRef.current!.getLayoutSnapshot().messages;
      const dragPositions = Array.from(
        { length: 12 },
        (_, index) => 600 * (index + 1),
      );
      for (const nextScrollTop of dragPositions) {
        act(() => {
          harness.setScrollTop(nextScrollTop);
          harness.scrollNode.dispatchEvent(new Event("scroll"));

          const targetMessage = layoutMessages.reduce(
            (current, message) =>
              message.estimatedTopPx <= nextScrollTop ? message : current,
            layoutMessages[0]!,
          );
          const hasMountedTargetPage = Array.from(
            harness.container.querySelectorAll<HTMLElement>(
              ".virtualized-message-slot",
            ),
          ).some((slot) => slot.dataset.messageId === targetMessage.messageId);
          expect(hasMountedTargetPage).toBe(true);
        });
      }

      const snapshot = virtualizerHandleRef.current!.getLayoutSnapshot();
      const mountedPageCount =
        snapshot.mountedPageRange.endIndex -
        snapshot.mountedPageRange.startIndex;
      expect(snapshot.visiblePageRange.startIndex).toBeGreaterThan(0);
      expect(snapshot.mountedPageRange.startIndex).toBeGreaterThan(0);
      expect(mountedPageCount).toBeLessThanOrEqual(32);
    } finally {
      harness.restore();
    }
  });

  it("suspends and resumes deferred rendering from the production scroll-input path", async () => {
    vi.useFakeTimers();
    const resumeListener = vi.fn();
    const harness = renderVirtualizedHarness({
      messages: makeTextMessages(4),
    });
    harness.scrollNode.addEventListener(
      DEFERRED_RENDER_RESUME_EVENT,
      resumeListener,
    );

    try {
      await act(async () => {
        await Promise.resolve();
      });

      act(() => {
        fireEvent.wheel(harness.scrollNode, { deltaY: 48 });
      });

      expect(
        harness.scrollNode.getAttribute(DEFERRED_RENDER_SUSPENDED_ATTRIBUTE),
      ).toBe("true");

      act(() => {
        vi.advanceTimersByTime(10);
      });

      expect(
        harness.scrollNode.getAttribute(DEFERRED_RENDER_SUSPENDED_ATTRIBUTE),
      ).toBeNull();
      expect(resumeListener).toHaveBeenCalledTimes(1);
    } finally {
      harness.scrollNode.removeEventListener(
        DEFERRED_RENDER_RESUME_EVENT,
        resumeListener,
      );
      harness.restore();
    }
  });

  it("keeps bottom-follow native smooth-scroll ticks out of user-scroll cooldown", async () => {
    let measuredSlotHeight = 180;
    const messages = makeTextMessages(3);
    const harness = renderVirtualizedHarness({
      clientHeight: 100,
      initialScrollTop: 400,
      messages,
      scrollHeight: () => 500 + (measuredSlotHeight - 180),
      slotHeight: () => measuredSlotHeight,
    });

    try {
      const slot = await waitFor(() => {
        const candidate = harness.container.querySelector(
          ".virtualized-message-slot",
        );
        expect(candidate).not.toBeNull();
        expect(harness.resizeCallbacks.has(candidate!)).toBe(true);
        return candidate!;
      });

      act(() => {
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "bottom_follow",
        });
      });

      act(() => {
        harness.setScrollTop(410);
        fireEvent.scroll(harness.scrollNode);
        harness.setScrollTop(420);
        fireEvent.scroll(harness.scrollNode);
      });

      harness.scrollWrites.length = 0;
      measuredSlotHeight = 260;
      await act(async () => {
        harness.resizeCallbacks.get(slot)?.(
          [] as unknown as ResizeObserverEntry[],
          {} as ResizeObserver,
        );
        await Promise.resolve();
        await Promise.resolve();
      });

      expect(harness.scrollWrites).toContain(480);
    } finally {
      harness.restore();
    }
  });

  it("restores the measured bottom exactly once after a renewed scroll cooldown", async () => {
    // A page measurement at the attached bottom during the user-scroll
    // cooldown defers its bottom restoration. Input that renews the cooldown
    // before the deferred retry fires must neither restore early nor lose the
    // retry: it re-arms against the latest input and restores exactly once.
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "performance"] });
    let measuredSlotHeight = 180;
    const harness = renderVirtualizedHarness({
      clientHeight: 100,
      initialScrollTop: 400,
      messages: makeTextMessages(3),
      scrollHeight: () => 500 + (measuredSlotHeight - 180),
      slotHeight: () => measuredSlotHeight,
      tailFollowIntent: true,
    });
    // Every bottom restoration first asks the owning pane to repin; with no
    // pane in this fixture it then writes the bottom itself. Count the
    // requests, since a restoration onto an unchanged position writes nothing.
    let bottomRestores = 0;
    const countBottomRestore = () => {
      bottomRestores += 1;
    };
    harness.scrollNode.addEventListener(
      MESSAGE_STACK_BOTTOM_REPIN_REQUEST_EVENT,
      countBottomRestore,
    );
    const advance = async (ms: number) => {
      await act(async () => {
        vi.advanceTimersByTime(ms);
        await Promise.resolve();
        await Promise.resolve();
      });
    };

    try {
      await act(async () => {
        await Promise.resolve();
        await Promise.resolve();
      });
      const slot = harness.container.querySelector(".virtualized-message-slot");
      expect(slot).not.toBeNull();
      expect(harness.resizeCallbacks.has(slot!)).toBe(true);

      // A downward wheel at the attached bottom cannot move the viewport: it
      // keeps bottom authority and starts the measurement cooldown.
      act(() => {
        fireEvent.wheel(harness.scrollNode, { deltaY: 48 });
      });
      const restoresBeforeMeasurement = bottomRestores;

      // The measured page grows by 40 px; its new physical bottom is 440.
      measuredSlotHeight = 220;
      await act(async () => {
        harness.resizeCallbacks.get(slot!)?.(
          [] as unknown as ResizeObserverEntry[],
          {} as ResizeObserver,
        );
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(bottomRestores).toBe(restoresBeforeMeasurement);

      const halfCooldown = VIRTUALIZED_USER_SCROLL_ADJUSTMENT_COOLDOWN_MS / 2;
      await advance(halfCooldown);
      // The reader is at the new physical bottom, so another downward wheel
      // there cannot move the viewport either; it only renews the cooldown.
      harness.setScrollTop(440);
      act(() => {
        fireEvent.wheel(harness.scrollNode, { deltaY: 48 });
      });
      // The original retry deadline passes inside the renewed cooldown.
      await advance(halfCooldown + 1);
      expect(bottomRestores).toBe(restoresBeforeMeasurement);

      await advance(VIRTUALIZED_USER_SCROLL_ADJUSTMENT_COOLDOWN_MS);
      expect(bottomRestores).toBe(restoresBeforeMeasurement + 1);
      expect(harness.scrollTop).toBe(440);

      await advance(VIRTUALIZED_USER_SCROLL_ADJUSTMENT_COOLDOWN_MS * 3);
      expect(bottomRestores).toBe(restoresBeforeMeasurement + 1);
    } finally {
      harness.scrollNode.removeEventListener(
        MESSAGE_STACK_BOTTOM_REPIN_REQUEST_EVENT,
        countBottomRestore,
      );
      harness.restore();
    }
  });

  it("repins after a boundary-only intent that cannot move the viewport", async () => {
    const messages = makeTextMessages(160);
    const clientHeight = 240;
    const harness = renderVirtualizedHarness({
      clientHeight,
      messages,
      preferInitialEstimatedBottomViewport: true,
      tailFollowIntent: true,
    });

    try {
      await waitFor(() => {
        expect(screen.getByText("message-160")).toBeInTheDocument();
      });

      act(() => {
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "bottom_follow",
        });
        notifyMessageStackUserScrollIntent(harness.scrollNode, {
          direction: "up",
          scrollKind: "incremental",
          viewportCanMove: false,
        });
        harness.setScrollTop(harness.scrollTop - 0.5);
        fireEvent.scroll(harness.scrollNode);
      });
      harness.scrollWrites.length = 0;

      act(() => {
        harness.rerenderWithMessages([
          ...messages,
          {
            author: "assistant",
            id: "message-161",
            text: "Message 161 streamed while attached",
            timestamp: "10:161",
            type: "text",
          },
        ]);
      });

      const bottomAfterStream = Math.max(
        harness.estimatedLayout.totalHeight - clientHeight,
        0,
      );
      await waitFor(() => {
        expect(harness.scrollWrites).toContain(bottomAfterStream);
      });
    } finally {
      harness.restore();
    }
  });

  it("keeps an immovable older-history boundary detached after prepend measurement", async () => {
    const allMessages = makeTextMessages(9);
    const residentMessages = allMessages.slice(4, 8);
    const hydratedMessages = allMessages.slice(0, 8);
    const clientHeight = 500;
    const harness = renderVirtualizedHarness({
      clientHeight,
      messageStartIndex: 4,
      messages: residentMessages,
      preferInitialEstimatedBottomViewport: true,
      tailFollowIntent: true,
    });

    try {
      await waitFor(() => {
        expect(screen.getByText("message-8")).toBeInTheDocument();
      });

      act(() => {
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "bottom_follow",
        });
        notifyMessageStackUserScrollIntent(harness.scrollNode, {
          detachFromBottomAtBoundary: true,
          direction: "up",
          scrollKind: "incremental",
          viewportCanMove: false,
        });
      });
      harness.scrollWrites.length = 0;

      act(() => {
        harness.rerenderWithWindow(hydratedMessages, 0);
      });
      await waitFor(() => {
        expect(screen.getByText("message-1")).toBeInTheDocument();
      });

      act(() => {
        harness.rerenderWithMessages(allMessages);
      });
      const bottomAfterStream = Math.max(
        harness.estimatedLayout.totalHeight - clientHeight,
        0,
      );
      await waitFor(() => {
        expect(screen.getByText("message-9")).toBeInTheDocument();
        expect(harness.scrollTop).toBeLessThan(bottomAfterStream);
        expect(harness.scrollWrites).not.toContain(bottomAfterStream);
      });
    } finally {
      harness.restore();
    }
  });

  it("does not let a body-owned ArrowUp frame resume virtualized bottom-follow", async () => {
    const messages = makeTextMessages(160);
    const clientHeight = 240;
    const harness = renderVirtualizedHarness({
      clientHeight,
      messages,
      preferInitialEstimatedBottomViewport: true,
      tailFollowIntent: true,
    });

    try {
      await waitFor(() => {
        expect(screen.getByText("message-160")).toBeInTheDocument();
      });

      act(() => {
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "bottom_follow",
        });
      });
      const bottomBeforeInput = harness.scrollTop;

      act(() => {
        notifyMessageStackUserScrollIntent(harness.scrollNode, {
          direction: "up",
          scrollKind: "incremental",
          viewportCanMove: true,
        });
        // Blink's first keyboard-scroll animation frame can remain inside the
        // one-pixel bottom-follow discriminator.
        harness.setScrollTop(bottomBeforeInput - 0.5);
        fireEvent.scroll(harness.scrollNode);
      });
      const detachedAfterFirstFrame = harness.scrollTop;
      harness.scrollWrites.length = 0;

      act(() => {
        harness.rerenderWithMessages([
          ...messages,
          {
            author: "assistant",
            id: "message-161",
            text: "Message 161 streamed after ArrowUp",
            timestamp: "10:161",
            type: "text",
          },
        ]);
      });

      const bottomAfterStream = Math.max(
        harness.estimatedLayout.totalHeight - clientHeight,
        0,
      );
      expect(detachedAfterFirstFrame).toBeLessThan(bottomBeforeInput);
      await waitFor(() => {
        expect(screen.getByText("message-161")).toBeInTheDocument();
        expect(harness.scrollTop).toBeLessThan(bottomAfterStream - 1);
        expect(harness.scrollWrites).not.toContain(bottomAfterStream);
      });
    } finally {
      harness.restore();
    }
  });

  it("does not rerender an unchanged mounted range for repeated bottom follow", async () => {
    const messages = makeTextMessages(80);
    let renderCount = 0;
    const harness = renderVirtualizedHarness({
      messages,
      preferInitialEstimatedBottomViewport: true,
      renderMessageCard: (message) => {
        renderCount += 1;
        return <article className="message-card">{message.id}</article>;
      },
    });

    try {
      await waitFor(() => {
        expect(screen.getByText("message-80")).toBeInTheDocument();
      });
      await act(async () => {
        await Promise.resolve();
        await Promise.resolve();
      });
      harness.setScrollTop(
        Math.max(harness.estimatedLayout.totalHeight - 500, 0),
      );

      // Establish bottom authority first; the initial signal is allowed to
      // replace a startup range with the real bottom range.
      act(() => {
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "bottom_follow",
        });
      });
      await act(async () => {
        await Promise.resolve();
      });
      const settledRenderCount = renderCount;

      // A subsequent live update with unchanged geometry resolves to the same
      // range and must not add a second render after the message commit.
      act(() => {
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "bottom_follow",
        });
      });
      await act(async () => {
        await Promise.resolve();
      });

      expect(renderCount).toBe(settledRenderCount);
      expect(screen.getByText("message-80")).toBeInTheDocument();
    } finally {
      harness.restore();
    }
  });

  it("keeps a user page jump detached after the previous bottom-follow cooldown expires", async () => {
    const messages = makeTextMessages(160);
    const clientHeight = 240;
    const harness = renderVirtualizedHarness({
      clientHeight,
      messages,
      preferInitialEstimatedBottomViewport: true,
      tailFollowIntent: true,
    });

    try {
      await waitFor(() => {
        expect(screen.getByText("message-160")).toBeInTheDocument();
      });

      act(() => {
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "bottom_follow",
        });
      });
      const pageJumpTarget = Math.max(
        harness.scrollTop - clientHeight * 0.85,
        0,
      );

      vi.useFakeTimers();
      act(() => {
        harness.setScrollTop(pageJumpTarget);
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "page_jump",
          scrollSource: "user",
        });
      });
      await act(async () => {
        // Outlive MESSAGE_STACK_BOTTOM_FOLLOW_SCROLL_MS. jsdom does not run a
        // real native smooth-scroll animation, so the App-level writer test
        // locks the behavior:auto cancellation and Fable's live browser check
        // remains the authoritative animation regression.
        await vi.advanceTimersByTimeAsync(1_500);
      });
      const bottomAfterCooldown = Math.max(
        harness.estimatedLayout.totalHeight - clientHeight,
        0,
      );
      expect(harness.scrollTop).toBeLessThan(
        bottomAfterCooldown - clientHeight * 0.8,
      );

      act(() => {
        harness.rerenderWithMessages([
          ...messages,
          {
            author: "assistant",
            id: "message-161",
            text: "Message 161 streamed after the page jump",
            timestamp: "10:161",
            type: "text",
          },
        ]);
      });

      const bottomAfterStream = Math.max(
        harness.estimatedLayout.totalHeight - clientHeight,
        0,
      );
      expect(harness.scrollTop).toBeLessThan(
        bottomAfterStream - clientHeight * 0.8,
      );
    } finally {
      harness.restore();
    }
  });

  it("bottom-pin mounts the bottom range without starting a boundary reveal", async () => {
    const messages = makeTextMessages(160);
    const harness = renderVirtualizedHarness({
      clientHeight: 240,
      messages,
      preferInitialEstimatedBottomViewport: true,
    });

    try {
      await waitFor(() => {
        expect(screen.getByText("message-160")).toBeInTheDocument();
      });

      vi.useFakeTimers();
      act(() => {
        harness.setScrollTop(0);
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "page_jump",
          scrollSource: "user",
        });
      });

      expect(screen.getByText("message-1")).toBeInTheDocument();

      await advanceIdleMountedRangeCompaction();
      expect(screen.queryByText("message-160")).not.toBeInTheDocument();

      act(() => {
        vi.useRealTimers();
      });

      act(() => {
        harness.setScrollTop(harness.estimatedLayout.totalHeight - 240);
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "bottom_pin",
        });
      });

      await waitFor(() => {
        expect(screen.getByText("message-160")).toBeInTheDocument();
      });
      expect(
        harness.scrollNode.dataset.virtualizedBottomBoundaryReveal,
      ).toBeUndefined();
    } finally {
      harness.restore();
    }
  });

  it("cancels bottom-boundary reveal authority synchronously on newer user input", async () => {
    const harness = renderVirtualizedHarness({
      clientHeight: 100,
      initialScrollTop: 900,
      messages: [],
      scrollHeight: () => 1_000,
    });

    try {
      act(() => {
        harness.rerenderWithMessages(makeTextMessages(24));
      });
      await act(async () => {
        await Promise.resolve();
      });
      harness.scrollWrites.length = 0;

      act(() => {
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "bottom_boundary",
        });
        expect(
          harness.scrollNode.dataset.virtualizedBottomBoundaryReveal,
        ).toBe("true");
        notifyMessageStackUserScrollIntent(harness.scrollNode, {
          direction: "up",
          scrollKind: "incremental",
          viewportCanMove: true,
        });
        expect(
          harness.scrollNode.dataset.virtualizedBottomBoundaryReveal,
        ).toBe(undefined);
        harness.setScrollTop(860);
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "incremental",
          scrollSource: "user",
        });
      });
      await act(async () => {
        await Promise.resolve();
        await Promise.resolve();
      });

      expect(harness.scrollTop).toBe(860);
      expect(harness.scrollWrites).not.toContain(900);
    } finally {
      harness.unmount();
      harness.restore();
    }
  });

  it("keeps bottom-boundary reveal authority for a downward wheel already at bottom", async () => {
    const harness = renderVirtualizedHarness({
      clientHeight: 100,
      initialScrollTop: 900,
      messages: [],
      scrollHeight: () => 1_000,
    });

    try {
      act(() => {
        harness.rerenderWithMessages(makeTextMessages(24));
      });
      await act(async () => {
        await Promise.resolve();
      });

      act(() => {
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "bottom_boundary",
        });
        expect(
          harness.scrollNode.dataset.virtualizedBottomBoundaryReveal,
        ).toBe("true");
        fireEvent.wheel(harness.scrollNode, { deltaY: 40 });
        expect(
          harness.scrollNode.dataset.virtualizedBottomBoundaryReveal,
        ).toBe("true");
      });
    } finally {
      harness.unmount();
      harness.restore();
    }
  });

  it("ignores a wheel already rejected by the pane capture arbiter", async () => {
    const harness = renderVirtualizedHarness({
      clientHeight: 100,
      initialScrollTop: 900,
      messages: [],
      scrollHeight: () => 1_000,
    });

    try {
      act(() => {
        harness.rerenderWithMessages(makeTextMessages(24));
      });
      await act(async () => {
        await Promise.resolve();
      });

      act(() => {
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "bottom_boundary",
        });
        expect(
          harness.scrollNode.dataset.virtualizedBottomBoundaryReveal,
        ).toBe("true");
        const rejectedWheel = new WheelEvent("wheel", {
          bubbles: true,
          cancelable: false,
          deltaY: -40,
        });
        markMessageStackWheelEventSuppressed(rejectedWheel);
        harness.scrollNode.dispatchEvent(rejectedWheel);
      });
      await act(async () => {
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(
        harness.scrollNode.dataset.virtualizedBottomBoundaryReveal,
      ).toBe("true");
    } finally {
      harness.unmount();
      harness.restore();
    }
  });

  it("keeps a saved position restore detached while mounting its virtualized range", async () => {
    const messages = makeTextMessages(160);
    const harness = renderVirtualizedHarness({
      clientHeight: 240,
      messages,
      preferInitialEstimatedBottomViewport: true,
    });

    try {
      await waitFor(() => {
        expect(screen.getByText("message-160")).toBeInTheDocument();
      });

      // The reused scroll container already reports zero, which is also the
      // virtualizer's last native position. A restore still has to replace the
      // estimated tail band with the incoming session's top band even though
      // the numeric scroll delta is exactly zero.
      act(() => {
        harness.setScrollTop(0);
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "position_restore",
        });
      });
      await waitFor(() => {
        expect(screen.getByText("message-1")).toBeInTheDocument();
        expect(screen.queryByText("message-160")).not.toBeInTheDocument();
      });

      act(() => {
        harness.setScrollTop(harness.estimatedLayout.totalHeight / 2);
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "position_restore",
        });
      });

      await waitFor(() => {
        const mountedMessageIds = Array.from(
          document.querySelectorAll<HTMLElement>("[data-message-id]"),
          (slot) =>
            Number.parseInt(
              slot.dataset.messageId?.replace("message-", "") ?? "",
              10,
            ),
        );
        expect(
          mountedMessageIds.some(
            (messageNumber) => messageNumber >= 60 && messageNumber <= 120,
          ),
        ).toBe(true);
      });
      expect(screen.queryByText("message-160")).not.toBeInTheDocument();
      expect(
        harness.scrollNode.dataset.virtualizedBottomBoundaryReveal,
      ).toBeUndefined();
    } finally {
      harness.restore();
    }
  });

  it("follows large streamed growth after the user manually scrolls back to bottom", async () => {
    let currentScrollHeight = 500;
    const messages = makeTextMessages(3);
    const harness = renderVirtualizedHarness({
      clientHeight: 100,
      initialScrollTop: 400,
      messages,
      scrollHeight: () => currentScrollHeight,
    });

    try {
      await waitFor(() => {
        expect(screen.getByText("message-1")).toBeInTheDocument();
      });

      vi.useFakeTimers();
      act(() => {
        fireEvent.mouseDown(harness.scrollNode);
        harness.setScrollTop(240);
        fireEvent.scroll(harness.scrollNode);
      });
      act(() => {
        harness.setScrollTop(400);
        fireEvent.scroll(harness.scrollNode);
      });

      await advanceIdleMountedRangeCompaction();

      harness.scrollWrites.length = 0;
      act(() => {
        currentScrollHeight = 590;
        harness.rerenderWithMessages([
          ...messages,
          {
            id: "message-4",
            type: "text",
            timestamp: "10:04",
            author: "assistant",
            text: "Message 4",
          },
        ]);
      });

      expect(harness.scrollWrites).toContain(490);
    } finally {
      harness.restore();
    }
  });

  it.each([
    {
      durationMs: 400, // Synthetic timed lease; real focus uses movement evidence.
      owner: "focus" as const,
    },
    {
      durationMs: MESSAGE_STACK_KEYBOARD_OWNERSHIP_MS,
      owner: "keyboard" as const,
    },
  ])(
    "follows streamed growth after $owner navigation reaches the physical bottom",
    async ({ durationMs, owner }) => {
      let currentScrollHeight = 500;
      const messages = makeTextMessages(3);
      const harness = renderVirtualizedHarness({
        clientHeight: 100,
        initialScrollTop: 400,
        messages,
        scrollHeight: () => currentScrollHeight,
      });

      try {
        await waitFor(() => {
          expect(screen.getByText("message-1")).toBeInTheDocument();
        });

        vi.useFakeTimers();
        act(() => {
          notifyMessageStackUserScrollIntent(harness.scrollNode, {
            direction: "up",
            scrollKind: "incremental",
            viewportCanMove: true,
          });
          harness.setScrollTop(240);
          notifyMessageStackScrollWrite(harness.scrollNode, {
            scrollKind: "incremental",
            scrollSource: "user",
          });
          fireEvent.scroll(harness.scrollNode);
        });
        act(() => {
          claimMessageStackNativeScrollOwnership(
            harness.scrollNode,
            { direction: "down", owner },
            durationMs,
          );
          harness.setScrollTop(400);
          fireEvent.scroll(harness.scrollNode);
        });

        await advanceIdleMountedRangeCompaction();
        harness.scrollWrites.length = 0;
        act(() => {
          currentScrollHeight = 590;
          harness.rerenderWithMessages([
            ...messages,
            {
              id: "message-4",
              type: "text",
              timestamp: "10:04",
              author: "assistant",
              text: "Message 4",
            },
          ]);
        });

        expect(harness.scrollWrites).toContain(490);
      } finally {
        harness.unmount();
        harness.restore();
      }
    },
  );

  it("rebuilds the rendered window after manual scroll starts from an active search result", async () => {
    const messages = makeTextMessages(160);
    const matchedKeys = new Set(
      messages.map((message) => `message:${message.id}`),
    );
    const harness = renderVirtualizedHarness({
      messages,
      conversationSearchQuery: "Message",
      conversationSearchMatchedItemKeys: matchedKeys,
      conversationSearchActiveItemKey: "message:message-140",
    });

    try {
      await waitFor(() => {
        expect(screen.getByText("message-140")).toBeInTheDocument();
      });
      expect(screen.queryByText("message-1")).not.toBeInTheDocument();

      vi.useFakeTimers();
      act(() => {
        harness.setScrollTop(0);
        fireEvent.scroll(harness.scrollNode);
      });

      expect(screen.getByText("message-1")).toBeInTheDocument();

      await advanceIdleMountedRangeCompaction();
      expect(screen.queryByText("message-140")).not.toBeInTheDocument();
    } finally {
      harness.restore();
    }
  });

  it("keeps a released search pin released for same-result query changes and rearms on active-result changes", async () => {
    const messages = makeTextMessages(160);
    const matchedKeys = new Set(
      messages.map((message) => `message:${message.id}`),
    );
    const harness = renderVirtualizedHarness({
      messages,
      conversationSearchQuery: "Message",
      conversationSearchMatchedItemKeys: matchedKeys,
      conversationSearchActiveItemKey: "message:message-140",
    });

    try {
      await waitFor(() => {
        expect(screen.getByText("message-140")).toBeInTheDocument();
      });

      act(() => {
        harness.setScrollTop(0);
        fireEvent.scroll(harness.scrollNode);
      });
      await waitFor(() => {
        expect(screen.getByText("message-1")).toBeInTheDocument();
      });
      expect(screen.queryByText("message-140")).not.toBeInTheDocument();
      expect(harness.scrollTop).toBe(0);

      act(() => {
        harness.rerenderWithSearch({
          conversationSearchQuery: "Message 140",
          conversationSearchMatchedItemKeys: matchedKeys,
          conversationSearchActiveItemKey: "message:message-140",
        });
      });
      await waitFor(() => {
        expect(screen.getByText("message-1")).toBeInTheDocument();
      });
      expect(screen.queryByText("message-140")).not.toBeInTheDocument();
      expect(harness.scrollTop).toBe(0);

      act(() => {
        harness.setScrollTop(0);
        fireEvent.scroll(harness.scrollNode);
      });
      await waitFor(() => {
        expect(screen.getByText("message-1")).toBeInTheDocument();
      });

      act(() => {
        harness.rerenderWithSearch({
          conversationSearchQuery: "Message",
          conversationSearchMatchedItemKeys: matchedKeys,
          conversationSearchActiveItemKey: "message:message-120",
        });
      });
      await waitFor(() => {
        expect(screen.getByText("message-120")).toBeInTheDocument();
      });

      act(() => {
        harness.rerenderWithSearch({
          conversationSearchQuery: "Message",
          conversationSearchMatchedItemKeys: matchedKeys,
          conversationSearchActiveItemKey: "message:message-140",
        });
      });
      await waitFor(() => {
        expect(screen.getByText("message-140")).toBeInTheDocument();
      });
    } finally {
      harness.restore();
    }
  });

  it("does not recenter the same active search match while the query is refined", async () => {
    const messages = makeTextMessages(160);
    const matchedKeys = new Set(
      messages.map((message) => `message:${message.id}`),
    );
    const harness = renderVirtualizedHarness({
      messages,
      conversationSearchQuery: "Message",
      conversationSearchMatchedItemKeys: matchedKeys,
      conversationSearchActiveItemKey: "message:message-140",
    });

    try {
      await waitFor(() => {
        expect(screen.getByText("message-140")).toBeInTheDocument();
        expect(harness.scrollTop).toBeGreaterThanOrEqual(18_000);
      });
      const scrollTopAfterInitialPin = harness.scrollTop;
      const scrollWriteCountAfterInitialPin = harness.scrollWrites.length;

      act(() => {
        harness.rerenderWithSearch({
          conversationSearchQuery: "Message 14",
          conversationSearchMatchedItemKeys: matchedKeys,
          conversationSearchActiveItemKey: "message:message-140",
        });
      });

      await waitFor(() => {
        expect(screen.getByText("message-140")).toBeInTheDocument();
      });
      expect(harness.scrollTop).toBe(scrollTopAfterInitialPin);
      expect(harness.scrollWrites).toHaveLength(
        scrollWriteCountAfterInitialPin,
      );
    } finally {
      harness.restore();
    }
  });

  it("rebuilds from a user-owned scroll write after an active search result", async () => {
    const messages = makeTextMessages(160);
    const matchedKeys = new Set(
      messages.map((message) => `message:${message.id}`),
    );
    const harness = renderVirtualizedHarness({
      messages,
      conversationSearchQuery: "Message",
      conversationSearchMatchedItemKeys: matchedKeys,
      conversationSearchActiveItemKey: "message:message-140",
    });

    try {
      await waitFor(() => {
        expect(screen.getByText("message-140")).toBeInTheDocument();
      });
      expect(screen.queryByText("message-1")).not.toBeInTheDocument();

      vi.useFakeTimers();
      act(() => {
        harness.setScrollTop(0);
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "page_jump",
          scrollSource: "user",
        });
      });

      expect(screen.getByText("message-1")).toBeInTheDocument();

      await advanceIdleMountedRangeCompaction();
      expect(screen.queryByText("message-140")).not.toBeInTheDocument();
    } finally {
      harness.restore();
    }
  });

  it("releases an active search pin from explicit wheel intent before a programmatic scroll write", async () => {
    const messages = makeTextMessages(160);
    const matchedKeys = new Set(
      messages.map((message) => `message:${message.id}`),
    );
    const harness = renderVirtualizedHarness({
      messages,
      conversationSearchQuery: "Message",
      conversationSearchMatchedItemKeys: matchedKeys,
      conversationSearchActiveItemKey: "message:message-140",
    });

    try {
      await waitFor(() => {
        expect(screen.getByText("message-140")).toBeInTheDocument();
      });
      expect(screen.queryByText("message-1")).not.toBeInTheDocument();

      vi.useFakeTimers();
      act(() => {
        // Wheel/touch/key intent can release the search pin before the pane's
        // follow-up scroll write arrives as a programmatic event.
        fireEvent.wheel(harness.scrollNode, { deltaY: -48 });
        harness.setScrollTop(0);
        notifyMessageStackScrollWrite(harness.scrollNode, {
          scrollKind: "page_jump",
        });
      });

      expect(screen.getByText("message-1")).toBeInTheDocument();

      await advanceIdleMountedRangeCompaction();
      expect(screen.queryByText("message-140")).not.toBeInTheDocument();
    } finally {
      harness.restore();
    }
  });

  it("keeps an active search pin during programmatic smooth upward native frames", async () => {
    const messages = makeTextMessages(160);
    const matchedKeys = new Set(
      messages.map((message) => `message:${message.id}`),
    );
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = {
      current: null,
    };
    const harness = renderVirtualizedHarness({
      messages,
      conversationSearchQuery: "Message",
      conversationSearchMatchedItemKeys: matchedKeys,
      conversationSearchActiveItemKey: "message:message-140",
      tailFollowIntent: true,
      virtualizerHandleRef,
    });

    try {
      await waitFor(() => {
        expect(screen.getByText("message-140")).toBeInTheDocument();
        expect(virtualizerHandleRef.current).not.toBeNull();
      });
      expect(screen.queryByText("message-1")).not.toBeInTheDocument();

      vi.useFakeTimers();
      act(() => {
        virtualizerHandleRef.current!.beginUserScrollNavigation();
        harness.setScrollTop(0);
        fireEvent.scroll(harness.scrollNode);
      });

      await advanceIdleMountedRangeCompaction();
      expect(screen.getByText("message-140")).toBeInTheDocument();
    } finally {
      harness.restore();
    }
  });

  it("uses the estimated search target when the mounted target has zero geometry", async () => {
    const messages = makeTextMessages(160);
    const matchedKeys = new Set(
      messages.map((message) => `message:${message.id}`),
    );
    const harness = renderVirtualizedHarness({
      messages,
      conversationSearchQuery: "Message",
      conversationSearchMatchedItemKeys: matchedKeys,
      conversationSearchActiveItemKey: "message:message-140",
      slotRect: (message) =>
        message.id === "message-140" ? { height: 0, top: 0 } : null,
    });

    try {
      await waitFor(() => {
        expect(screen.getByText("message-140")).toBeInTheDocument();
        expect(
          harness.container.querySelector('[data-message-id="message-140"]'),
        ).toBeInTheDocument();
        expect(harness.scrollTop).toBeGreaterThanOrEqual(18_000);
        expect(harness.scrollTop).toBeLessThan(19_000);
      });
    } finally {
      harness.restore();
    }
  });

  it("keeps the virtualizer handle stable while a search result remains pinned", async () => {
    const messages = makeTextMessages(160);
    const matchedKeys = new Set(
      messages.map((message) => `message:${message.id}`),
    );
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = {
      current: null,
    };
    let renderCount = 0;
    const harness = renderVirtualizedHarness({
      messages,
      conversationSearchQuery: "Message",
      conversationSearchMatchedItemKeys: matchedKeys,
      conversationSearchActiveItemKey: "message:message-140",
      renderMessageCard: (message) => {
        renderCount += 1;
        return <article className="message-card">{message.id}</article>;
      },
      virtualizerHandleRef,
    });

    try {
      await waitFor(() => {
        expect(screen.getByText("message-140")).toBeInTheDocument();
        expect(virtualizerHandleRef.current).not.toBeNull();
        expect(harness.scrollTop).toBeGreaterThanOrEqual(18_000);
        expect(harness.scrollTop).toBeLessThan(19_000);
      });
      const initialHandle = virtualizerHandleRef.current!;
      expect(initialHandle.jumpToMessageIndex(170)).toBe(false);
      const renderCountBeforeRerender = renderCount;

      act(() => {
        harness.rerenderWithSearch({
          conversationSearchQuery: "Message",
          conversationSearchMatchedItemKeys: matchedKeys,
          conversationSearchActiveItemKey: "message:message-140",
        });
      });

      await waitFor(() => {
        const renderDelta = renderCount - renderCountBeforeRerender;
        expect(renderDelta).toBeGreaterThanOrEqual(5);
        expect(renderDelta).toBeLessThan(120);
        expect(virtualizerHandleRef.current).toBe(initialHandle);
      });

      const expandedMessages = makeTextMessages(180);
      const expandedMatchedKeys = new Set(
        expandedMessages.map((message) => `message:${message.id}`),
      );
      act(() => {
        harness.rerenderWithMessages(expandedMessages, {
          conversationSearchQuery: "Message",
          conversationSearchMatchedItemKeys: expandedMatchedKeys,
          conversationSearchActiveItemKey: "message:message-140",
        });
      });

      await waitFor(() => {
        expect(virtualizerHandleRef.current).toBe(initialHandle);
        expect(initialHandle.getLayoutSnapshot().messageCount).toBe(180);
      });

      act(() => {
        expect(
          initialHandle.jumpToMessageIndex(170, {
            align: "center",
            flush: true,
          }),
        ).toBe(true);
      });

      await waitFor(() => {
        expect(screen.getByText("message-171")).toBeInTheDocument();
      });
    } finally {
      harness.restore();
    }
  });

  it("clears the virtualizer handle ref on unmount", async () => {
    const virtualizerHandleRef: VirtualizedConversationMessageListHandleRef = {
      current: null,
    };
    const harness = renderVirtualizedHarness({
      messages: makeTextMessages(48),
      virtualizerHandleRef,
    });

    try {
      await waitFor(() => {
        expect(virtualizerHandleRef.current).not.toBeNull();
      });

      harness.unmount();
      expect(virtualizerHandleRef.current).toBeNull();
    } finally {
      harness.restore();
    }
  });
});
