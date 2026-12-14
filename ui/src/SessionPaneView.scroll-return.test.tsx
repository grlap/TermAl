// Owns cross-session restoration on the pane's reused scroll node, including
// measurements queued by the outgoing virtualizer before the tab changes.
import { act, cleanup, fireEvent, render, renderHook } from "@testing-library/react";
import { useInsertionEffect, type ReactNode } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { DelegationFanInMessage } from "./delegation-fan-in-message";
import { LongPeerMessage } from "./long-peer-message";
import { MarkdownContent } from "./markdown-content";
import {
  markMessageStackVirtualizerPositionCorrection,
  notifyMessageStackScrollWrite,
} from "./message-stack-scroll-sync";
import * as diagrams from "./mermaid-render";
import { requestResponseBoardSourceNavigation } from "./response-board-navigation";
import { prependSessionHistoryPage } from "./session-history";
import {
  addSessionHistoryPageDemandListener,
  completeSessionHistoryPageDemand,
  requestSessionHistoryAroundPage,
  type SessionHistoryPageDemand,
} from "./session-history-demand";
import { useSessionPaneScrollState } from "./SessionPaneView.scroll";
import { installAnimationFrameHarness, params, session } from "./SessionPaneView.scroll.fixtures";
import { ConversationMessageList } from "./panels/AgentSessionPanel";
import { useConversationMarkerJump } from "./panels/conversation-markers";
import { usePagedMessageNavigation } from "./panels/conversation-navigation";
import { useResponseBoardSourceNavigation } from "./panels/response-board-source-navigation";
import { VirtualizedConversationMessageList } from "./panels/VirtualizedConversationMessageList";
import { useConversationHistoryScroll } from "./panels/useConversationHistoryScroll";
import type { PaneScrollPosition } from "./pane-scroll-position-migration";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

function renderSwitchingConversation(
  ordinary: boolean | "auto" | "history" = false,
  contentA?: ReactNode,
  disclosure?: { queued: boolean; content: ReactNode },
  { messageStartIndex = 0, withHistory = false, virtualShift = 0, initialRows = 29 }:
    { messageStartIndex?: number; withHistory?: boolean; virtualShift?: number; initialRows?: number } = {},
) {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "performance"] });
  const frames = installAnimationFrameHarness(1_000 / 60);
  const observers = new Map<ResizeObserverCallback, Set<Element>>();
  vi.stubGlobal("ResizeObserver", class {
    constructor(private readonly callback: ResizeObserverCallback) {
      observers.set(callback, new Set());
    }
    observe(target: Element) { observers.get(this.callback)?.add(target); }
    unobserve(target: Element) { observers.get(this.callback)?.delete(target); }
    disconnect() { observers.delete(this.callback); }
  });
  const sessions = Object.fromEntries(["a", "b"].map((id) => [id, {
    ...session(false), id, hasOlderHistory: false, messagesLoaded: true, messageCount: 1,
    messages: [{ ...session(false).messages[0]!, id: `message-${id}` }],
  }]));
  if (disclosure && !disclosure.queued) {
    const a = sessions.a!;
    sessions.a = { ...a, messages: [...a.messages, { ...a.messages[0]!, id: "disclosure" }], messageCount: 2 };
  }
  const heights: Record<string, number> = { a: disclosure ? 1_100 : 1_000, b: 1_200 };
  let incomingHeight = 0;
  let delivered = false;
  let committedPrompts = sessions.a!.pendingPrompts;
  let olderHeight = 0;
  let pendingLayout: { height: number; older: number; incoming?: number } | undefined;
  let olderCount = 1;
  const lastPage = ordinary === "history";
  const laterRows = lastPage ? 19 : ordinary === "auto" ? initialRows - 2 : 0;
  if (laterRows) {
    const a = sessions.a!;
    const row = a.messages[0]!;
    const messages = [
      ...(lastPage ? [] : [{ ...row, id: "older" }]), row,
      ...Array.from({ length: laterRows }, (_, i) => ({ ...row, id: `later-${i}` })),
    ];
    sessions.a = {
      ...a, messages,
      messageCount: messages.length + (lastPage ? 1 : 0),
      hasOlderHistory: lastPage,
      messagesLoaded: !lastPage,
    };
    olderHeight = lastPage ? 0 : 100;
    heights.a! += olderHeight + laterRows * 100;
  }
  const positions: Record<string, PaneScrollPosition> = {};
  const shared = {
    ...params(sessions.a!), paneScrollPositions: positions,
    paneShouldStickToBottomRef: { current: {} as Record<string, boolean | undefined> },
  };
  let activeId = "a";
  let historyKey = 0;
  let historyStart = lastPage ? 1 : 0;
  // Read the prefix from the committed DOM. The list's layout effects run
  // before the parent history hook applies its estimate correction.
  const prefix = () => withHistory && (!lastPage || node.querySelector(".virtualized-message-list"))
    ? Number(node.querySelector<HTMLElement>(".conversation-history-window")?.dataset.prefix ?? 0)
    : 0;
  const contentHeight = () => heights[activeId]! + prefix();
  let viewportHeight = 200;
  let visible = false;
  let top = 0;
  let node!: HTMLElement;
  let state!: ReturnType<typeof useSessionPaneScrollState>;
  let pendingScrollToBottomRequest: Parameters<typeof useSessionPaneScrollState>[0]["pendingScrollToBottomRequest"] = null;
  const writes: number[] = [];
  const bindNode = (mounted: HTMLElement | null) => {
    if (!mounted) return;
    node = mounted;
    state.messageStackRef.current = node;
    Object.defineProperties(node, {
      clientHeight: { configurable: true, get: () => viewportHeight },
      clientWidth: { get: () => 1_000 },
      scrollHeight: { configurable: true, get: contentHeight },
      scrollTop: {
        get: () => {
          if (withHistory) top = Math.min(top, contentHeight() - viewportHeight);
          return top;
        },
        set: (value: number) => {
          top = Math.min(Math.max(value, 0), contentHeight() - viewportHeight);
          writes.push(top);
        },
      },
      scrollTo: { value: ({ top: value }: ScrollToOptions) => {
        if (typeof value === "number") node.scrollTop = value;
      } },
    });
  };
  vi.spyOn(Element.prototype, "getBoundingClientRect").mockImplementation(function (this: Element) {
    const messageId = this.getAttribute("data-message-id");
    const queued = this.getAttribute("data-session-search-item-key") === "pendingPrompt:prompt-a";
    const firstHeight = disclosure || delivered || committedPrompts?.length
      ? 1_000 : heights.a! - incomingHeight - olderHeight - laterRows * 100;
    const queueIndex = committedPrompts?.findIndex(prompt =>
      this.getAttribute("data-session-search-item-key") === `pendingPrompt:${prompt.id}`) ?? -1;
    const queuedStart = olderHeight + firstHeight + laterRows * 100 + incomingHeight;
    const laterIndex = messageId?.startsWith("later-") ? Number(messageId.slice(6)) : null;
    const olderIndex = messageId?.startsWith("older-") ? Number(messageId.slice(6)) : null;
    const wrapsHistory = withHistory && this.matches(".conversation-history-window, .session-conversation-page");
    const height = this === node ? viewportHeight
      : wrapsHistory ? contentHeight()
      : laterIndex !== null || queueIndex >= 0 ? 100
      : messageId === "older" || olderIndex !== null ? olderHeight / olderCount
      : messageId === "incoming" ? incomingHeight
      : queued || messageId === "prompt-a" || messageId === "disclosure" ? heights.a! - queuedStart
      : messageId === "message-a" || messageId === "other-a" ? firstHeight
      : heights[activeId]!;
    const start = queueIndex >= 0 ? queuedStart + queueIndex * 100
      : queued || messageId === "prompt-a" ? queuedStart
      : messageId === "incoming" && !disclosure?.queued && !delivered ? heights.a! - incomingHeight
      : olderIndex !== null ? olderIndex * height
      : laterIndex !== null ? olderHeight + firstHeight + laterIndex * 100 +
        (this.classList.contains("virtualized-message-slot") ? virtualShift : 0)
      : messageId === "disclosure" || messageId === "incoming" ? queuedStart - incomingHeight
      : messageId === "message-a" || messageId === "other-a" ? olderHeight : 0;
    const y = this === node ? 0 : start + (wrapsHistory ? 0 : prefix()) - node.scrollTop;
    return { height, width: 1_000, top: y, bottom: y + height,
      left: 0, right: 1_000, x: 0, y, toJSON: () => ({}) };
  });
  function renderCard(id: string) {
    if (id === "disclosure") return <article>{disclosure?.content}</article>;
    return <article>{id === "message-a" ? contentA ?? id : id}</article>;
  }
  const ordinaryList = () => ordinary === "auto" ? sessions[activeId]!.messages.length < 30 : ordinary === true;
  function Conversation() {
    const activeSession = sessions[activeId]!;
    // The new rows increase the scroll range only when React inserts them.
    useInsertionEffect(() => {
      committedPrompts = sessions.a!.pendingPrompts;
      if (pendingLayout) {
        olderHeight = pendingLayout.older;
        incomingHeight = pendingLayout.incoming ?? incomingHeight;
        heights.a = pendingLayout.height;
        pendingLayout = undefined;
      }
    });
    state = useSessionPaneScrollState({
      ...shared, activeSession, defaultScrollToBottom: true,
      isActive: true, isSessionTabActive: visible,
      scrollStateKey: `pane-1:${activeId}`,
      pendingScrollToBottomRequest,
      visibleContentSignature: `${activeId}:${activeSession.messageCount}:${activeSession.pendingPrompts?.length ?? 0}`,
      visibleMessageContentSignature: `${activeId}:${activeSession.messageCount}`,
    });
    return <section ref={bindNode} className="message-stack"
      onScroll={state.handleMessageStackScroll}
      onWheel={state.handleMessageStackUserScrollIntent}
      onMouseDown={state.handleMessageStackUserScrollIntent}
      onTouchStart={state.handleMessageStackTouchStart}
      onTouchMove={state.handleMessageStackUserScrollIntent}
    >{visible && <div key={activeId} className="session-conversation-page">
      {withHistory ? <HistoryWindow /> : renderWindow()}
      {!!activeSession.pendingPrompts?.length && <div className="conversation-queued-tail">
        {activeSession.pendingPrompts.map(prompt => (
          <div key={prompt.id} className="message-slot" data-session-search-item-key={`pendingPrompt:${prompt.id}`}>
            {prompt.text}
          </div>
        ))}
      </div>}
      {activeId === "a" && !activeSession.hasNewerHistory && disclosure?.queued && <div className="conversation-queued-tail">
        <div className="message-slot" data-session-search-item-key="pendingPrompt:prompt-a">{disclosure.content}</div>
      </div>}
    </div>}</section>;
  }
  let navigate!: ReturnType<typeof useConversationHistoryScroll>["navigate"];
  let arrows!: ReturnType<typeof usePagedMessageNavigation>;
  let requestOlderPage: () => Promise<boolean> = async () => false;
  function HistoryWindow() {
    const start = activeId === "a" ? historyStart : 0;
    const resident = sessions[activeId]!.messages.length;
    const history = useConversationHistoryScroll({
      scrollContainerRef: state.messageStackRef, virtualizerHandleRef: state.virtualizerHandleRef,
      isActive: true, sessionId: activeId, scrollStateKey: `pane-1:${activeId}`,
      messageStartIndex: start, messageCount: start + resident, renderedMessageCount: resident,
      onNavigateStart: state.beginOverviewNavigation,
      tailFollowIntent: state.liveTailPinned,
    });
    navigate = history.navigate;
    // As in SessionConversationPage, the arrow effect sees newly resident
    // messages in the same commit that measures the history prefix.
    const messages = sessions[activeId]!.messages.map(message =>
      message.type === "text" && (message.id === "message-a" || message.id === "older")
        ? { ...message, author: "you" as const } : message);
    const jump = useConversationMarkerJump({
      sessionId: activeId, historyWindowKey: messages[0]!.id, messageStartIndex: start,
      scrollContainerRef: state.messageStackRef, virtualizerHandleRef: state.virtualizerHandleRef,
      onConversationSearchItemMount() {},
    });
    arrows = usePagedMessageNavigation({
      ...jump, sessionId: activeId, messages, hasOlderHistory: start > 0, hasNewerHistory: false,
      requestOlderPage: () => requestOlderPage(), requestNewerPage: async () => false,
    });
    return renderWindow(history);
  }
  function renderWindow(history?: ReturnType<typeof useConversationHistoryScroll>) {
    const activeSession = sessions[activeId]!;
    const start = withHistory ? historyStart : messageStartIndex;
    const List = lastPage || ordinary === "auto" ? ConversationMessageList : VirtualizedConversationMessageList;
    return (
      <div className="conversation-history-window" key={historyKey}
        ref={history?.contentRef} data-prefix={history?.prefixHeight}>
        {ordinary === true ? activeSession.messages.map((message) =>
          <div key={message.id} className="message-slot" data-message-id={message.id}>
            {renderCard(message.id)}
          </div>,
        ) : <List
          forceVirtualized={activeSession.hasOlderHistory || activeSession.hasNewerHistory}
          pendingUserInputMessageIds={new Set()} onConversationSearchItemMount={() => {}}
          isActive tailFollowIntentIsAuthoritative
          preferInitialEstimatedBottomViewport={ordinary === "auto"}
          sessionId={activeId} messages={activeSession.messages}
          visiblePendingPrompts={activeSession.pendingPrompts}
          messageStartIndex={activeId === "a" ? start : 0}
          historyBeforePx={history?.prefixHeight}
          historyAfterPx={history?.suffixHeight}
          historyPrefixCorrectionPending={history?.prefixCorrectionPending}
          scrollContainerRef={state.messageStackRef}
          virtualizerHandleRef={state.virtualizerHandleRef}
          tailFollowIntent={state.liveTailPinned}
          renderMessageCard={(message) => renderCard(message.id)}
          onApprovalDecision={() => {}} onUserInputSubmit={async () => {}}
          onMcpElicitationSubmit={() => {}} onCodexAppRequestSubmit={() => {}}
          conversationSearchQuery="" conversationSearchMatchedItemKeys={new Set()}
          conversationSearchActiveItemKey={null}
        />}
      </div>
    );
  }
  const view = render(<Conversation />);
  visible = true;
  view.rerender(<Conversation />);
  const nextFrame = () => {
    const callbacks = [...frames.animationFrames.values()];
    frames.animationFrames.clear();
    act(() => callbacks.forEach((callback) => callback(performance.now() + 17)));
  };
  const settle = (deliverScroll = true) => {
    frames.drainAnimationFrames();
    act(() => vi.runOnlyPendingTimers());
    frames.drainAnimationFrames();
    if (deliverScroll) fireEvent.scroll(node);
  };
  const notifyMeasurement = (target: Element = node.querySelector(ordinaryList()
    ? ".session-conversation-page" : ".virtualized-message-slot")!) => {
    expect(target).not.toBeNull();
    act(() => {
      for (const [callback, targets] of [...observers]) {
        if (targets.has(target)) callback([], {} as ResizeObserver);
      }
    });
  };
  settle();
  return {
    node, writes, settle, nextFrame, notifyMeasurement,
    get historyPrefix() { return prefix(); },
    publishLastPage(height = 300) {
      const current = sessions.a!;
      const result = prependSessionHistoryPage({
        current,
        requestedBefore: "message-a",
        page: {
          messages: [{ ...current.messages[0]!, id: "older" }],
          hasMore: false,
          messageCount: current.messageCount,
          revision: 1, sessionMutationStamp: 1, serverInstanceId: "test",
        },
      });
      if (result.kind !== "applied") throw new Error(result.kind);
      sessions.a = {
        ...current,
        messages: result.session.messages,
        hasOlderHistory: !!result.session.hasOlderHistory,
        messagesLoaded: !!result.session.messagesLoaded,
      };
      historyStart = result.session.messageStartIndex!;
      pendingLayout = { height: heights.a! + height, older: height };
      view.rerender(<Conversation />);
    },
    setHistoryStart(start: number) {
      historyStart = start;
      view.rerender(<Conversation />);
    },
    async replaceHistoryWindow() {
      historyKey++;
      await act(async () => { view.rerender(<Conversation />); });
    },
    jumpToMessage() {
      const handle = state.virtualizerHandleRef.current!;
      act(() => {
        handle.beginUserScrollNavigation();
        handle.jumpToMessageId("message-a", { viewportOffsetPx: -240 });
      });
    },
    jumpFromOverview(position: number) {
      act(() => { void navigate(position); });
    },
    previousPrompt(request: () => Promise<boolean>) {
      requestOlderPage = request;
      act(() => arrows.navigateToAdjacentMessage("message-a", "userPrompt", "previous"));
    },
    jumpFromBoard(messageId: string) {
      const refs = { scrollContainerRef: state.messageStackRef, virtualizerHandleRef: state.virtualizerHandleRef };
      const requestHistoryAround = (position: number) => requestSessionHistoryAroundPage(activeId, position);
      const board = renderHook(() => {
        const { jumpToMessageId } = useConversationMarkerJump({
          ...refs, sessionId: activeId, historyWindowKey: sessions[activeId]!.messages[0]!.id,
          messageStartIndex: historyStart,
          onConversationSearchItemMount() {},
        });
        useResponseBoardSourceNavigation({
          ...refs, sessionId: activeId, jumpToMessageId, requestHistoryAround, subscriberKey: refs,
        });
      });
      act(() => requestResponseBoardSourceNavigation({ sessionId: activeId, messageId, messagePosition: 0 }));
      return board;
    },
    jumpToMarker(messageId: string, loadHistory = false, onMissingMessageJump?: () => boolean) {
      const { result, unmount, rerender } = renderHook(() => useConversationMarkerJump({
        sessionId: activeId, historyWindowKey: sessions[activeId]!.messages[0]!.id,
        messageStartIndex: historyStart, onMissingMessageJump,
        requestMarkerHistoryAround: loadHistory
          ? position => requestSessionHistoryAroundPage(activeId, position) : undefined,
        scrollContainerRef: state.messageStackRef, virtualizerHandleRef: state.virtualizerHandleRef,
        onConversationSearchItemMount() {},
      }));
      act(() => result.current.jumpToMarker({
        id: "checkpoint", kind: "custom", name: "Earlier", color: "#8ab4f8",
        sessionId: activeId, messageId, messageIndexHint: 0, createdBy: "user",
        createdAt: "2026-05-02", updatedAt: "2026-05-02",
      }));
      if (!loadHistory) unmount();
      return { unmount, rerender };
    },
    get saved() { return positions[`pane-1:${activeId}`]!; },
    get liveTailPinned() { return state.liveTailPinned; },
    get followIntent() { return shared.paneShouldStickToBottomRef.current[`pane-1:${activeId}`]; },
    end() { act(() => state.scrollMessageStackToBoundary("bottom")); },
    requestHistoryBoundary(boundary: "top" | "bottom") {
      sessions[activeId] = {
        ...sessions[activeId]!, hasOlderHistory: boundary === "top", hasNewerHistory: boundary === "bottom",
      };
      view.rerender(<Conversation />);
      act(() => state.scrollMessageStackToBoundary(boundary));
    },
    capture() { act(() => state.captureDetachedMessageStackPosition()); },
    requestFollow() {
      pendingScrollToBottomRequest = { sessionId: activeId, token: 1, reattach: true };
      view.rerender(<Conversation />);
    },
    setHasNewerHistory(hasNewerHistory: boolean) {
      sessions[activeId] = { ...sessions[activeId]!, hasNewerHistory };
      view.rerender(<Conversation />);
    },
    resizeBeforeMeasurement(height: number) {
      heights[activeId] = height;
      top = Math.min(top, contentHeight() - viewportHeight);
    },
    stageHeightOfA(height: number) {
      if (activeId === "a") pendingLayout = { height, older: olderHeight };
      else heights.a = height;
    },
    resizeBoundary(incoming: number, measure = true) {
      // Transfer height between adjacent cards without changing the page total.
      incomingHeight = incoming;
      if (!measure) return;
      notifyMeasurement();
      settle(false);
    },
    deferUntilPrepend() {
      const a = sessions.a!;
      const height = heights.a!;
      const prefix = olderHeight;
      sessions.a = { ...a, messages: a.messages.slice(-1) };
      olderHeight = 0;
      heights.a = incomingHeight;
      return () => {
        sessions.a = a;
        pendingLayout = { height, older: prefix };
        view.rerender(<Conversation />);
      };
    },
    deferInactiveRows(showOtherRows = false) {
      const a = sessions.a!;
      const height = heights.a!;
      const originalOlderHeight = olderHeight;
      sessions.a = showOtherRows
        ? { ...a, messages: a.messages.map((row) => row.id === "message-a" ? { ...row, id: "other-a" } : row) }
        : { ...a, messages: [], messagesLoaded: false };
      if (!showOtherRows) heights.a = viewportHeight;
      return () => {
        sessions.a = a;
        heights.a = height;
        olderHeight = originalOlderHeight;
        view.rerender(<Conversation />);
      };
    },
    resizeViewport(height: number, deliverScroll = true) {
      viewportHeight = height;
      const previousTop = top;
      top = Math.min(top, heights[activeId]! - viewportHeight);
      if (deliverScroll && top !== previousTop) fireEvent.scroll(node);
      notifyMeasurement(node);
      settle(false);
    },
    resize(height: number, deliverNativeFirst: boolean) {
      heights[activeId] = height;
      top = Math.min(top, height - viewportHeight);
      if (deliverNativeFirst) fireEvent.scroll(node);
      notifyMeasurement();
      settle();
    },
    select(id: string) {
      act(() => state.captureDetachedMessageStackPosition());
      activeId = id;
      // Browser layout may clamp the shared node when the shorter tab mounts.
      top = Math.min(top, heights[id]! - viewportHeight);
      view.rerender(<Conversation />);
    },
    prependToA(height: number, deliverScroll = true, count = 1, beforeFrame?: () => void) {
      const a = sessions.a!;
      const older = Array.from({ length: count }, (_, i) => ({
        ...a.messages[0]!, id: i === 0 ? "older" : `older-${i}`,
      }));
      sessions.a = { ...a, messages: [...older, ...a.messages], messageCount: a.messageCount + count };
      olderCount = count;
      pendingLayout = { height: (pendingLayout?.height ?? heights.a!) + height, older: height };
      if (withHistory) historyStart = Math.max(0, historyStart - count);
      view.rerender(<Conversation />);
      beforeFrame?.();
      settle(deliverScroll);
    },
    resizeEarlierSlot(height: number, pageGrowth: number, beforeMeasurement?: () => void) {
      olderHeight = height;
      heights.a! += pageGrowth;
      top = Math.min(top, heights[activeId]! - viewportHeight);
      beforeMeasurement?.();
      if (activeId === "a") notifyMeasurement(node.querySelector('[data-message-id="older"]')!);
    },
    removeQueuedPrompt(height: number) {
      disclosure = undefined;
      heights.a! -= height;
    },
    deliverPromptAfterOutput(height: number) {
      const a = sessions.a!;
      const output = { ...a.messages[0]!, id: "incoming" };
      const prompt = { id: "prompt-a", type: "text" as const, author: "you" as const,
        text: "Pending prompt", timestamp: output.timestamp };
      sessions.a = { ...a, messages: [...a.messages, output, prompt], messageCount: a.messageCount + 2 };
      disclosure = undefined;
      delivered = true;
      pendingLayout = { height: heights.a! + height, older: olderHeight, incoming: height };
      view.rerender(<Conversation />);
    },
    replaceQueueHeadFromA() {
      const a = sessions.a!;
      const [first, ...rest] = a.pendingPrompts!;
      sessions.a = { ...a, pendingPrompts: [...rest, { ...first!, id: "replacement" }] };
      view.rerender(<Conversation />);
    },
    removeLastPromptFromA() {
      const a = sessions.a!;
      sessions.a = { ...a, pendingPrompts: a.pendingPrompts!.slice(0, -1) };
      pendingLayout = { height: heights.a! - 100, older: olderHeight };
      view.rerender(<Conversation />);
    },
    appendPromptToA() {
      const a = sessions.a!;
      const pending = a.pendingPrompts ?? [];
      const prompt = { id: `queue-${pending.length}`, text: "Pending", timestamp: a.messages[0]!.timestamp };
      sessions.a = { ...a, pendingPrompts: [...pending, prompt] };
      pendingLayout = { height: heights.a! + 100, older: olderHeight };
      view.rerender(<Conversation />);
      notifyMeasurement(node.querySelector(".session-conversation-page")!);
      settle(false);
    },
    appendToA(height = 90, text?: string, deliverScroll = true) {
      const a = sessions.a!;
      const incoming = { ...a.messages[0]!, id: "incoming", ...(text ? { text } : {}) };
      sessions.a = { ...a, messages: [...a.messages, incoming], messageCount: a.messageCount + 1 };
      if (activeId === "a" && (disclosure?.queued || ordinary === "auto")) {
        pendingLayout = { height: heights.a! + height, older: olderHeight, incoming: height };
      } else {
        incomingHeight = height;
        heights.a! += height;
      }
      view.rerender(<Conversation />);
      if (activeId === "a") {
        notifyMeasurement(node.querySelector(".session-conversation-page")!);
        settle(deliverScroll);
      }
    },
    queueMeasuredGrowth() {
      heights[activeId]! += 7;
      notifyMeasurement();
      // Deliver the measurement frame, but switch tabs before its bottom
      // correction's following frame. Keep each native event independent.
      nextFrame();
      expect(frames.animationFrames.size).toBeGreaterThan(0);
    },
  };
}

function returnToDetachedConversation(ordinary = false, contentA?: ReactNode, options?: { withHistory?: boolean }) {
  const view = renderSwitchingConversation(ordinary, contentA, undefined, options);
  fireEvent.wheel(view.node, { deltaY: -120 });
  fireEvent.scroll(view.node);
  view.select("b");
  view.settle();
  view.select("a");
  view.settle();
  expect(view.node.scrollTop).toBe(680);
  return view;
}

function returnToLoadingImage(ordinary: boolean, trailing: number, attached = false) {
  let loaded = true;
  const view = renderSwitchingConversation(ordinary, <img alt="preview" ref={(image) => {
    if (image) Object.defineProperty(image, "complete", { configurable: true, get: () => loaded });
  }} />);
  if (!attached) {
    fireEvent.wheel(view.node, { deltaY: -120 });
    fireEvent.scroll(view.node);
  }
  view.select("b");
  view.settle();
  loaded = false;
  view.stageHeightOfA(300);
  if (trailing) view.appendToA(trailing);
  view.select("a");
  view.settle();
  return {
    view,
    finishWithoutResize(event: "load" | "error") {
      loaded = true;
      fireEvent[event](view.node.querySelector("img")!);
      view.settle(false);
    },
    finish(imageCardHeight = 1_000) {
      loaded = true;
      view.resize(imageCardHeight + trailing, false);
    },
  };
}

describe("conversation tab return", () => {
  it.each([false, true])("keeps A's reader anchor after B's queued measurement (queued=%s)", (queued) => {
    const view = renderSwitchingConversation();
    fireEvent.wheel(view.node, { deltaY: -120 });
    fireEvent.scroll(view.node);
    const readerTop = view.node.scrollTop;
    expect(readerTop).toBe(680);
    expect(view.saved.shouldStick).toBe(false);
    view.select("b");
    view.settle();
    expect(view.node.scrollTop).toBe(1_000);
    expect(view.saved.shouldStick).toBe(true);
    if (queued) view.queueMeasuredGrowth();
    view.select("a");
    expect(view.node.scrollTop, "synchronous restoration").toBe(readerTop);
    view.writes.length = 0;
    view.settle();
    expect(view.node.scrollTop, "after outgoing measurement callbacks").toBe(readerTop);
    expect(view.saved.shouldStick).toBe(false);
    expect(view.writes.every((value) => Math.abs(value - readerTop) <= 0.5)).toBe(true);
  });

  it.each([false, true])("keeps a detached A at its message when it gets output while B is active (ordinary=%s)", (ordinary) => {
    const view = renderSwitchingConversation(ordinary);
    fireEvent.wheel(view.node, { deltaY: -120 });
    fireEvent.scroll(view.node);
    view.select("b");
    view.settle();
    view.appendToA();
    expect(view.node.scrollTop).toBe(1_000);
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(680);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -680 });
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([true, false].flatMap((ordinary) => [
    { gesture: "horizontal", top: 800, scrollFirst: false },
    { gesture: "horizontal", top: 730, scrollFirst: false },
    { gesture: "horizontal", top: 730, scrollFirst: true },
    { gesture: "horizontal", top: 797, scrollFirst: false },
    { gesture: "horizontal", top: 797, scrollFirst: true },
    { gesture: "nested", top: 800, scrollFirst: false },
    { gesture: "nested", top: 797, scrollFirst: false },
    { gesture: "nested", top: 797, scrollFirst: true },
    { gesture: "shrink", top: 750, scrollFirst: true },
    { gesture: "shrink", top: 747, scrollFirst: true },
  ].map((row) => ({ ...row, ordinary }))))(
    "follows actual stack travel during a $gesture pan (ordinary=$ordinary, top=$top, scrollFirst=$scrollFirst)",
    ({ ordinary, gesture, top, scrollFirst }) => {
      const view = renderSwitchingConversation(ordinary);
      const limit = gesture === "shrink" ? 750 : 800;
      const move = () => {
        if (gesture === "shrink") view.resizeBeforeMeasurement(950);
        if (top !== limit) view.node.scrollTop = top;
        if (scrollFirst) fireEvent.scroll(view.node);
      };
      if (gesture === "nested") panInsideMessage(view.node, move);
      else panAcrossMessage(view.node, false, move);
      expect.soft(view.liveTailPinned).toBe(top === limit);
      view.select("b");
      view.settle();
      view.appendToA();
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(top === limit ? limit + 90 : top);
      expect(view.liveTailPinned).toBe(top === limit);
    },
  );

  it.each([false, true].flatMap((ordinary) => [
    { gesture: "nested", update: "append" },
    { gesture: "horizontal", update: "resize" },
    { gesture: "pointer", update: "resume" },
  ].map((row) => ({ ...row, ordinary }))))(
    "keeps outer travel during a $gesture gesture when $update beats scroll and release (ordinary=$ordinary)",
    ({ ordinary, gesture, update }) => {
      const view = renderSwitchingConversation(ordinary);
      const move = () => {
        view.node.scrollTop = 797;
        view.writes.length = 0;
        if (update === "append") view.appendToA(90, undefined, false);
        if (update === "resize") {
          view.resizeBeforeMeasurement(1_090);
          view.notifyMeasurement();
        }
        if (update === "resume") view.requestFollow();
        view.settle(false);
        expect.soft(view.writes.filter((top) => top !== 797)).toEqual([]);
        expect.soft(view.node.scrollTop).toBe(797);
      };
      if (gesture === "nested") panInsideMessage(view.node, move);
      else if (gesture === "horizontal") panAcrossMessage(view.node, false, move);
      else {
        fireEvent.mouseDown(view.node.querySelector("article")!);
        move();
        fireEvent.mouseUp(document);
      }
      fireEvent.scroll(view.node);
      expect.soft(view.liveTailPinned).toBe(false);
      view.select("b");
      view.settle();
      view.stageHeightOfA(1_180);
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(797);
      expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -797 });
      expect(view.liveTailPinned).toBe(false);
    },
  );

  it.each([false, true])("keeps following after a stationary padding click (ordinary=%s)", (ordinary) => {
    const view = renderSwitchingConversation(ordinary);
    const press = { button: 0, clientX: 5, clientY: 100 };
    fireEvent.mouseDown(view.node, press);
    fireEvent.mouseUp(document, press);
    expect.soft(view.liveTailPinned).toBe(true);
    view.select("b");
    view.settle();
    view.appendToA();
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(890);
    expect(view.liveTailPinned).toBe(true);
  });

  it.each([false, true])("keeps following output written mid-pan before its scroll (ordinary=%s)", (ordinary) => {
    const view = renderSwitchingConversation(ordinary);
    const article = view.node.querySelector("article")!;
    fireEvent.touchStart(article, { touches: [{ clientX: 80, clientY: 100 }] });
    view.appendToA(90, undefined, false);
    expect(view.node.scrollTop).toBe(890);
    fireEvent.touchMove(article, { touches: [{ clientX: 20, clientY: 101 }] });
    fireEvent.touchEnd(article, { touches: [] });
    view.select("b");
    view.settle();
    view.stageHeightOfA(1_180);
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(980);
    expect(view.liveTailPinned).toBe(true);
  });

  it.each([
    { ordinary: true, change: "growth before resume" },
    { ordinary: true, change: "scroll before resume frame" },
    { ordinary: true, change: "clamp at release" },
    { ordinary: false, change: "clamp at release" },
  ])("keeps following through $change without outer travel (ordinary=$ordinary)", ({ ordinary, change }) => {
    const view = renderSwitchingConversation(ordinary);
    panInsideMessage(view.node, () => {
      if (change === "clamp at release") {
        view.resizeBeforeMeasurement(950);
      } else {
        view.resizeBeforeMeasurement(1_090);
        view.requestFollow();
        if (change === "scroll before resume frame") fireEvent.scroll(view.node);
        view.settle(false);
        expect(view.node.scrollTop).toBe(890);
      }
    });
    view.appendToA();
    expect(view.liveTailPinned).toBe(true);
    expect(view.node.scrollTop).toBe(view.node.scrollHeight - view.node.clientHeight);
  });

  it.each([false, true])("keeps an attached A at its tail after B's queued measurement (incoming=%s)", (incoming) => {
    const view = renderSwitchingConversation();
    view.select("b");
    view.settle();
    if (incoming) view.appendToA();
    view.queueMeasuredGrowth();
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(incoming ? 890 : 800);
    expect(view.saved.shouldStick).toBe(true);
  });

  it.each([
    { ordinary: true, nativeFirst: true },
    { ordinary: true, nativeFirst: false },
    { ordinary: false, nativeFirst: true },
    { ordinary: false, nativeFirst: false },
  ])("retains A's anchor through a temporary height clamp ($ordinary, $nativeFirst)", ({ ordinary, nativeFirst }) => {
    const view = renderSwitchingConversation(ordinary);
    fireEvent.wheel(view.node, { deltaY: -120 });
    fireEvent.scroll(view.node);
    const anchor = view.saved.anchor;
    expect(anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -680 });
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(680);
    // A late compact placeholder constrains the viewport by five pixels.
    // Neither its native clamp nor the restored rich content is user input.
    view.resize(875, nativeFirst);
    expect(view.node.scrollTop).toBe(675);
    expect(view.saved.anchor).toEqual(anchor);
    view.resize(1_000, nativeFirst);
    expect(view.node.scrollTop).toBe(680);
    expect(view.saved.anchor).toEqual(anchor);
    expect(view.saved.shouldStick).toBe(false);
  });

  it.each([false, true])("restores after a temporary viewport expansion without a message resize (ordinary=%s)", (ordinary) => {
    const view = returnToDetachedConversation(ordinary);
    view.resizeViewport(325);
    expect(view.node.scrollTop).toBe(675);
    view.resizeViewport(200);
    expect(view.node.scrollTop).toBe(680);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -680 });
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([false, true])("keeps the reading point when viewport measurements precede native scroll (ordinary=%s)", (ordinary) => {
    const view = returnToDetachedConversation(ordinary);
    view.resizeViewport(325, false);
    expect(view.node.scrollTop).toBe(675);
    view.resizeViewport(200);
    fireEvent.scroll(view.node);
    expect(view.node.scrollTop).toBe(680);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -680 });
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([false, true])("restores a point unreachable at activation without waiting for a scroll event (ordinary=%s)", (ordinary) => {
    const view = renderSwitchingConversation(ordinary);
    fireEvent.wheel(view.node, { deltaY: -120 });
    fireEvent.scroll(view.node);
    view.select("b");
    view.settle();
    view.resizeViewport(325);
    view.select("a");
    expect(view.node.scrollTop).toBe(675);
    view.resizeViewport(200);
    expect(view.node.scrollTop).toBe(680);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -680 });
  });

  it.each([false, true])("lets newer reader movement override a pending viewport restore (ordinary=%s)", (ordinary) => {
    const view = returnToDetachedConversation(ordinary);
    view.resizeViewport(325);
    fireEvent.wheel(view.node, { deltaY: -20 });
    fireEvent.scroll(view.node);
    view.resizeViewport(200);
    expect(view.node.scrollTop).toBe(655);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -655 });
  });

  it.each(["up", "end"])("lets newer %s navigation replace the clamped reader anchor", (navigation) => {
    const view = returnToDetachedConversation();
    view.resize(875, true);
    if (navigation === "up") fireEvent.wheel(view.node, { deltaY: -20 });
    else view.end();
    view.settle();
    expect(view.node.scrollTop).toBe(navigation === "up" ? 655 : 675);
    view.resize(1_000, true);
    expect(view.node.scrollTop).toBe(navigation === "up" ? 655 : 800);
    expect(view.saved.shouldStick).toBe(navigation === "end");
  });

  it("finishes restoring an ordinary pane when the last two pixels return separately", () => {
    const view = returnToDetachedConversation(true);
    view.resize(875, true);
    expect(view.node.scrollTop).toBe(675);
    view.resize(878, true);
    expect(view.node.scrollTop).toBe(678);
    view.resize(880, true);
    expect(view.node.scrollTop).toBe(680);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([
    { ordinary: true, trailing: 0 }, { ordinary: false, trailing: 0 },
    { ordinary: true, trailing: 1_000 }, { ordinary: false, trailing: 1_000 },
  ])("keeps the reading point when a settled card reloads (ordinary=$ordinary, trailing=$trailing)", ({ ordinary, trailing }) => {
    const view = returnToDetachedConversation(ordinary);
    if (trailing) view.appendToA(trailing);
    const card = view.node.querySelector("article")!;
    card.setAttribute("data-deferred-content-pending", "true");
    view.resize(300 + trailing, !trailing);
    expect.soft(view.node.scrollTop).toBe(100);
    card.removeAttribute("data-deferred-content-pending");
    view.resize(1_000 + trailing, false);
    expect(view.node.scrollTop).toBe(680);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([
    { ordinary: true, trailing: 0 },
    { ordinary: false, trailing: 0 },
    { ordinary: true, trailing: 1_000 },
    { ordinary: false, trailing: 1_000 },
  ])("restores the diagram after loading (ordinary=$ordinary, trailing=$trailing)", async ({ ordinary, trailing }) => {
    const diagram = { svg: '<svg viewBox="0 0 500 900"></svg>', diagramType: "flowchart" };
    let finish!: () => void;
    const nextDiagram = new Promise<typeof diagram>((resolve) => {
      finish = () => resolve(diagram);
    });
    vi.spyOn(diagrams, "renderMermaidDiagramWithBundleFallback")
      .mockResolvedValueOnce(diagram)
      .mockReturnValue(nextDiagram);
    const view = renderSwitchingConversation(ordinary,
      <MarkdownContent markdown={["```mermaid", "flowchart TD", "A --> B", "```"].join("\n")} />,
    );
    await act(async () => {});
    expect(view.node.querySelector("iframe")).toBeInTheDocument();
    fireEvent.wheel(view.node, { deltaY: -120 });
    fireEvent.scroll(view.node);
    view.select("b");
    view.settle();
    view.stageHeightOfA(300);
    if (trailing) view.appendToA(trailing);
    view.select("a");
    view.settle();
    expect(view.node.querySelector("iframe")).toBeNull();
    expect(view.node.scrollTop, "keep the loading card visible").toBe(100);
    await act(async () => { finish(); });
    expect(view.node.querySelector("iframe")).toBeInTheDocument();
    view.resize(1_000 + trailing, false);
    expect(view.node.scrollTop).toBe(680);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -680 });
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([
    { ordinary: true, trailing: 0 },
    { ordinary: false, trailing: 0 },
    { ordinary: true, trailing: 1_000 },
    { ordinary: false, trailing: 1_000 },
  ])("recovers after a remounted image loads (ordinary=$ordinary, trailing=$trailing)", ({ ordinary, trailing }) => {
    const { view, finish } = returnToLoadingImage(ordinary, trailing);
    expect(view.node.scrollTop, "keep the loading card visible").toBe(100);
    finish();
    expect(view.node.scrollTop).toBe(680);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -680 });
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([true, false])("keeps the reader on the loading card through staged measurements (ordinary=%s)", (ordinary) => {
    const { view, finish } = returnToLoadingImage(ordinary, 1_000);
    // Later rows make 680 reachable in the stack, but the saved point is
    // still outside the first card. Even an intermediate write is visible.
    for (const height of [400, 679]) {
      view.writes.length = 0;
      view.resize(height + 1_000, false);
      const limit = height - view.node.clientHeight;
      expect.soft(view.writes.filter((top) => top > limit)).toEqual([]);
      expect(view.node.scrollTop).toBe(limit);
    }
    // The final two pixels put the saved point inside the card.
    finish(681);
    expect(view.node.scrollTop).toBe(680);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -680 });
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([true, false])("finishes the return when a fractional resize reveals the point (ordinary=%s)", (ordinary) => {
    const { view, finish } = returnToLoadingImage(ordinary, 1_000);
    view.resize(1_679.875, false);
    expect(view.node.scrollTop).toBe(479.875);
    finish(680.125);
    expect(view.node.scrollTop).toBe(680);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([true, false])("retains the point if the placeholder shrinks again before loading (ordinary=%s)", (ordinary) => {
    const { view, finish } = returnToLoadingImage(ordinary, 1_000);
    // A fractional sliver can round out of view at a whole scroll pixel.
    view.writes.length = 0;
    view.resize(1_680.125, false);
    expect(view.writes.filter((top) => top > 480.125)).toEqual([]);
    expect(view.node.scrollTop).toBe(480.125);
    view.resize(1_900, false);
    expect(view.node.scrollTop).toBe(680);
    view.resize(1_300, false);
    expect(view.node.scrollTop).toBe(100);
    finish();
    expect(view.node.scrollTop).toBe(680);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([true, false])("keeps a newer native jump when deferred content is below the restored point (ordinary=%s)", (ordinary) => {
    const view = renderSwitchingConversation(ordinary, <div data-deferred-content-pending="true" ref={(block) => {
      if (!block) return;
      const slot = block.closest("[data-message-id]")!;
      block.getBoundingClientRect = () => new DOMRect(0, slot.getBoundingClientRect().top + 920, 1_000, 80);
    }} />);
    fireEvent.wheel(view.node, { deltaY: -120 });
    fireEvent.scroll(view.node);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(680);
    // A marker's scrollIntoView moves the stack without a wheel or key.
    view.node.scrollTop = 240;
    fireEvent.scroll(view.node);
    view.appendToA();
    expect(view.node.scrollTop).toBe(240);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(240);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([
    { ordinary: true, event: "load" }, { ordinary: true, event: "error" },
    { ordinary: false, event: "load" }, { ordinary: false, event: "error" },
  ] as const)("finishes on image $event without a resize (ordinary=$ordinary)", ({ ordinary, event }) => {
    const { view, finishWithoutResize } = returnToLoadingImage(ordinary, 1_000);
    view.resize(1_680.125, false);
    expect(view.node.scrollTop).toBe(480.125);
    finishWithoutResize(event);
    expect(view.node.scrollTop).toBe(680);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -680 });
    expect(view.liveTailPinned).toBe(false);
  });

  it.each(["no scroll", "native scroll", "newer move"])("uses the latest measured clamp with %s", (delivery) => {
    const { view, finish } = returnToLoadingImage(false, 0);
    for (const height of [480, 300]) {
      view.resizeBeforeMeasurement(height);
      view.notifyMeasurement();
      view.settle(false);
      expect(view.node.scrollTop).toBe(height - 200);
    }
    if (delivery === "native scroll") fireEvent.scroll(view.node);
    const move = delivery === "newer move";
    if (move) view.node.scrollTop = 99;
    view.writes.length = 0;
    finish();
    if (move) expect(view.writes).toEqual([]);
    expect(view.node.scrollTop).toBe(move ? 99 : 680);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: move ? -99 : -680 });
    expect(view.liveTailPinned).toBe(false);
  });

  it("restores the last fractional step of a virtualized return", () => {
    const { view, finish } = returnToLoadingImage(false, 0);
    view.resize(879.25, false);
    expect(view.node.scrollTop).toBe(679.25);
    finish(880);
    expect(view.node.scrollTop).toBe(680);
    expect(view.liveTailPinned).toBe(false);
  });

  describe.each([true, false])("card reload (ordinary=%s)", (ordinary) => {
    it.each(["measure", "scroll", "tab", "move"])("retains the settled card after passive reflow unless moved (first=%s)", (first) => {
      const view = returnToDetachedConversation(ordinary);
      view.appendToA(1_000);
      view.resizeBeforeMeasurement(1_500);
      if (first === "move") view.node.scrollTop = 720;
      const expected = first === "move" ? 720 : 300;
      view.writes.length = 0;
      if (first === "scroll") fireEvent.scroll(view.node);
      if (first !== "tab") {
        act(() => {
          view.notifyMeasurement();
          expect.soft(view.node.scrollTop).toBe(expected);
        });
        view.settle(false);
      }
      expect(view.writes.every((top) => top === expected)).toBe(true);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(expected);
      expect(view.saved.anchor).toEqual(first === "move"
        ? { messageId: "incoming", viewportOffsetPx: -220 }
        : { messageId: "message-a", viewportOffsetPx: -300 });
      expect(view.liveTailPinned).toBe(false);
    });

    function shortenAfterInactiveOutput(trailing: number) {
      const view = renderSwitchingConversation(ordinary, <div data-deferred-content-pending="true" />);
      fireEvent.wheel(view.node, { deltaY: -120 });
      fireEvent.scroll(view.node);
      view.select("b");
      view.settle();
      view.appendToA(trailing);
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(680);
      const placeholder = view.node.querySelector("[data-deferred-content-pending]")!;
      placeholder.removeAttribute("data-deferred-content-pending");
      view.resizeBeforeMeasurement(500 + trailing);
      view.writes.length = 0;
      return view;
    }

    it.each([
      { trailing: 90, first: "measure", expected: 390 },
      { trailing: 300, first: "measure", expected: 300 },
      { trailing: 1_000, first: "measure", expected: 300 },
      { trailing: 1_000, first: "scroll", expected: 300 },
      { trailing: 1_000, first: "tab", expected: 300 },
    ])("keeps the shorter card visible after inactive output (trailing=$trailing, first=$first)", ({ trailing, first, expected }) => {
      const view = shortenAfterInactiveOutput(trailing);
      expect(view.node.scrollTop).toBe(Math.min(680, 300 + trailing));
      if (first === "scroll") fireEvent.scroll(view.node);
      if (first !== "tab") {
        act(() => {
          view.notifyMeasurement();
          // The ResizeObserver must restore the card before a deferred layout commit.
          expect(view.node.scrollTop).toBe(expected);
        });
        view.settle(false);
        if (trailing === 90) expect(view.writes).toEqual([]);
        expect(view.node.scrollTop).toBe(expected);
        expect(view.saved.anchor?.messageId).toBe("message-a");
      }
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(expected);
      expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -expected });
      expect(view.liveTailPinned).toBe(false);
    });

    it("respects a newer move into inactive output before measuring the shorter card", () => {
      const view = shortenAfterInactiveOutput(1_000);
      view.node.scrollTop = 720;
      view.writes.length = 0;
      view.notifyMeasurement();
      view.settle(false);
      expect(view.writes).toEqual([]);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(720);
      expect(view.saved.anchor).toEqual({ messageId: "incoming", viewportOffsetPx: -220 });
      expect(view.liveTailPinned).toBe(false);
    });

    it("keeps the provisional position when a card already loading at activation settles shorter", () => {
      const { view, finish } = returnToLoadingImage(ordinary, 90);
      expect(view.node.scrollTop).toBe(100);
      view.writes.length = 0;
      finish(500);
      expect(view.writes).toEqual([]);
      expect(view.node.scrollTop).toBe(100);
      expect(view.liveTailPinned).toBe(false);
    });

    it.each([
      { first: "measure", move: false },
      { first: "scroll", move: false },
      { first: "tab", move: false },
      { first: "measure", move: true },
      { first: "scroll", move: true },
      { first: "tab", move: true },
    ])("preserves the chosen message when a late reload initially fits the point (first=$first, move=$move)", ({
      first, move,
    }) => {
      const view = returnToDetachedConversation(ordinary);
      view.appendToA(1_000);
      const card = view.node.querySelector("article")!;
      card.setAttribute("data-deferred-content-pending", "true");
      view.resizeBeforeMeasurement(1_900);
      view.notifyMeasurement();
      view.settle(first === "scroll");
      expect(view.node.scrollTop).toBe(680);

      if (move) view.node.scrollTop = 720;
      card.removeAttribute("data-deferred-content-pending");
      view.resizeBeforeMeasurement(1_500);
      view.writes.length = 0;
      if (first === "scroll") fireEvent.scroll(view.node);
      if (first !== "tab") {
        view.notifyMeasurement();
        view.settle(false);
        if (move) expect(view.writes).toEqual([]);
        expect.soft(view.node.scrollTop).toBe(move ? 720 : 300);
      }
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(move ? 720 : 300);
      expect(view.saved.anchor).toEqual(move
        ? { messageId: "incoming", viewportOffsetPx: -220 }
        : { messageId: "message-a", viewportOffsetPx: -300 });
      expect(view.liveTailPinned).toBe(false);
    });

    function startLateImageReload(deliverScroll: boolean) {
      let loaded = true;
      const view = returnToDetachedConversation(ordinary, <img alt="preview" ref={(image) => {
        if (image) Object.defineProperty(image, "complete", { configurable: true, get: () => loaded });
      }} />);
      view.appendToA(90);
      loaded = false;
      view.resizeBeforeMeasurement(390);
      expect(view.node.scrollTop).toBe(190);
      view.notifyMeasurement();
      view.settle(deliverScroll);
      expect(view.node.scrollTop).toBe(100);
      return {
        view,
        finish(height = 1_000, deliver: "scroll" | "measure" | "none" = "scroll") {
          loaded = true;
          view.resizeBeforeMeasurement(height + 90);
          if (deliver === "none") return;
          view.notifyMeasurement();
          view.settle(deliver === "scroll");
        },
      };
    }

    it.each([true, false])("keeps the original point through another switch (scroll delivered=%s)", (deliverScroll) => {
      const { view, finish } = startLateImageReload(deliverScroll);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(100);
      finish();
      expect(view.node.scrollTop).toBe(680);
      expect(view.liveTailPinned).toBe(false);
    });

    it("keeps a move back to the loading position when load beats the last resize", () => {
      const { view, finish } = startLateImageReload(true);
      finish(1_000, "none");
      fireEvent.load(view.node.querySelector("img")!);
      view.settle(false);
      expect(view.node.scrollTop).toBe(680);
      view.node.scrollTop = 100;
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(100);
      expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -100 });
      expect(view.liveTailPinned).toBe(false);
    });

    it.each([true, false])("keeps a newer jump to the end across a switch (scroll delivered=%s)", (deliverScroll) => {
      const { view, finish } = startLateImageReload(deliverScroll);
      view.node.scrollTop = 190;
      if (deliverScroll) fireEvent.scroll(view.node);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect.soft(view.node.scrollTop).toBe(190);
      finish();
      expect(view.node.scrollTop).toBe(190);
      expect(view.liveTailPinned).toBe(false);
    });

    it.each(["scroll", "measure", "none", "regrowth"] as const)("keeps the visible position when the card settles shorter (delivery=%s)", (next) => {
      const { view, finish } = startLateImageReload(true);
      view.writes.length = 0;
      finish(500, next === "regrowth" ? "measure" : next);
      if (next === "regrowth") finish(1_000, "measure");
      expect(view.writes).toEqual([]);
      expect(view.node.scrollTop).toBe(100);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(100);
      expect(view.liveTailPinned).toBe(false);
    });
  });

  it.each([
    { ordinary: true, top: 40 }, { ordinary: false, top: 40 },
    { ordinary: false, top: 99 }, { ordinary: false, top: 100.75 },
  ])("keeps a jump to $top during a late card reload before its scroll event (ordinary=$ordinary)", ({ ordinary, top }) => {
    const view = returnToDetachedConversation(ordinary);
    view.appendToA(1_000);
    const card = view.node.querySelector("article")!;
    card.setAttribute("data-deferred-content-pending", "true");
    view.resize(1_300, false);
    expect(view.node.scrollTop).toBe(100);
    view.node.scrollTop = top;
    card.removeAttribute("data-deferred-content-pending");
    view.writes.length = 0;
    view.resize(2_000, false);
    expect(view.writes).toEqual([]);
    expect(view.node.scrollTop).toBe(top);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each(["load", "tab"])("retains an owned provisional write when %s beats scroll delivery", (first) => {
    const { view, finishWithoutResize } = returnToLoadingImage(false, 1_000);
    view.resizeBeforeMeasurement(1_480);
    view.notifyMeasurement();
    view.settle(false);
    expect(view.node.scrollTop).toBe(280);
    if (first === "tab") {
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
    }
    view.resizeBeforeMeasurement(2_000);
    finishWithoutResize("load");
    expect(view.node.scrollTop).toBe(680);
    expect(view.liveTailPinned).toBe(false);
  });

  describe.each([true, false])("fractional move during image load (ordinary=%s)", (ordinary) => {
    it.each([
      { landing: 100, top: 99.5, first: "scroll" }, { landing: 100, top: 99.5, first: "resize" },
      { landing: 100, top: 100.5, first: "tab" }, { landing: 280, top: 279.5, first: "scroll" },
      { landing: 280, top: 279.25, first: "scroll" }, { landing: 280, top: 279.25, first: "resize" },
    ])("keeps a fractional move to $top when $first arrives first", ({ landing, top, first }) => {
      const { view, finish } = returnToLoadingImage(ordinary, 1_000);
      if (landing === 280) {
        view.resizeBeforeMeasurement(1_480);
        view.notifyMeasurement();
        view.settle(false);
      }
      expect(view.node.scrollTop).toBe(landing);
      view.node.scrollTop = top;
      if (first === "scroll") fireEvent.scroll(view.node);
      if (first === "tab") {
        view.select("b");
        view.settle();
        view.select("a");
        view.settle();
        expect(view.node.scrollTop).toBe(top);
      }
      view.writes.length = 0;
      finish();
      expect(view.writes).toEqual([]);
      expect(view.node.scrollTop).toBe(top);
      expect(view.liveTailPinned).toBe(false);
    });
  });

  it.each([
    { ordinary: true, first: "scroll" }, { ordinary: false, first: "scroll" },
    { ordinary: true, first: "load" }, { ordinary: true, first: "tab" },
    { ordinary: false, first: "load" }, { ordinary: false, first: "tab" },
  ])("keeps an upward jump when $first arrives first (ordinary=$ordinary)", ({ ordinary, first }) => {
    const { view, finishWithoutResize } = returnToLoadingImage(ordinary, 1_000);
    view.resize(1_900, false);
    expect(view.node.scrollTop).toBe(680);
    view.node.scrollTop = 240;
    if (first === "scroll") fireEvent.scroll(view.node);
    if (first === "tab") {
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
    }
    finishWithoutResize("load");
    view.resize(2_000, false);
    expect(view.node.scrollTop).toBe(240);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -240 });
  });

  it("mounts the saved page before restoring a point deeper than the card estimate", () => {
    // A partial first page puts two cards on opposite sides of the page
    // boundary. The estimate puts the saved point deep in the next page.
    const view = renderSwitchingConversation(false, undefined, undefined, { messageStartIndex: 7 });
    view.resize(2_000, false);
    view.end();
    view.settle();
    fireEvent.wheel(view.node, { deltaY: -300 });
    fireEvent.scroll(view.node);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -1_500 });
    view.select("b");
    view.settle();
    view.resize(3_000, false);
    view.end();
    view.settle();
    view.appendToA(2_500, "later output\n".repeat(100));
    view.select("a");
    view.settle();
    const slot = view.node.querySelector('[data-message-id="message-a"]');
    expect(slot?.getBoundingClientRect().top).toBe(-1_500);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([
    { ordinary: false, before: 99.625, after: 100.375, growth: 0.75 },
    { ordinary: false, before: 100, after: 140, growth: 0 },
    { ordinary: true, before: 100, after: 102, growth: 2 },
    { ordinary: true, before: 100, after: 140, growth: 0 },
  ])("holds the visible message through earlier slot changes (ordinary=$ordinary, growth=$growth)", ({ ordinary, before, after, growth }) => {
    const view = returnToDetachedConversation(ordinary);
    view.prependToA(before);
    if (ordinary) {
      view.node.scrollTop = 680 + before;
      fireEvent.scroll(view.node);
    }
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    const slot = view.node.querySelector('[data-message-id="message-a"]')!;
    const offset = slot.getBoundingClientRect().top;
    expect(offset).toBeLessThan(0);
    view.resizeEarlierSlot(after, growth);
    // ResizeObserver delivers before paint. A correction in the next
    // animation frame would let the text jump for one frame.
    expect(slot.getBoundingClientRect().top).toBe(offset);
    view.settle();
    expect(slot.getBoundingClientRect().top).toBe(offset);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([
    { deliverScroll: true, move: "none", expected: 940 },
    { deliverScroll: false, move: "none", expected: 940 },
    { deliverScroll: true, move: "before", expected: 920 },
    { deliverScroll: false, move: "before", expected: 920 },
    { deliverScroll: true, move: "after", expected: 840 },
    { deliverScroll: false, move: "after", expected: 840 },
  ])("recovers a clamped slot correction on viewport resize (scroll=$deliverScroll, move=$move)",
    ({ deliverScroll, move, expected }) => {
      const view = returnToDetachedConversation();
      view.prependToA(100);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      const slot = view.node.querySelector('[data-message-id="message-a"]')!;
      expect(slot.getBoundingClientRect().top).toBe(-680);
      if (move === "before") {
        view.node.scrollTop = 760;
        view.notifyMeasurement(slot);
      }

      // The first row gains exactly what the second loses. The reader's
      // point still exists, but the full correction cannot fit.
      view.resizeEarlierSlot(260, 0);
      view.settle(deliverScroll);
      expect(view.node.scrollTop).toBe(900);
      expect(slot.getBoundingClientRect().top).toBe(-640);
      if (move === "after") view.node.scrollTop = 840;
      view.writes.length = 0;
      view.resizeViewport(150);
      expect(view.node.scrollTop).toBe(expected);
      expect(slot.getBoundingClientRect().top).toBe(260 - expected);
      if (move === "after") expect(view.writes).toEqual([]);
      view.settle();
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(expected);
      expect(view.liveTailPinned).toBe(false);
    });

  it.each([
    { scrollFirst: true, reachedEnd: false },
    { scrollFirst: false, reachedEnd: false },
    { scrollFirst: true, reachedEnd: true },
    { scrollFirst: false, reachedEnd: true },
  ])("follows only a drag that reached the end before the slot correction (scrollFirst=$scrollFirst, reachedEnd=$reachedEnd)",
    ({ scrollFirst, reachedEnd }) => {
      const view = returnToDetachedConversation();
      view.prependToA(100);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(780);
      const slot = view.node.querySelector('[data-message-id="message-a"]')!;
      const article = slot.querySelector("article")!;
      fireEvent.mouseDown(article, { button: 0 });
      view.node.scrollTop = reachedEnd ? 900 : 800;
      if (scrollFirst) fireEvent.scroll(view.node);
      view.notifyMeasurement(slot);
      view.resizeEarlierSlot(260, 0);
      view.settle();
      fireEvent.mouseUp(article, { button: 0 });
      expect(view.node.scrollTop).toBe(900);
      expect(view.liveTailPinned).toBe(reachedEnd);

      view.resizeViewport(100);
      if (!reachedEnd) expect(view.node.scrollTop).toBe(960);
      // Attached panes repin on the containing window's resize notification.
      fireEvent.resize(window);
      expect(view.node.scrollTop).toBe(reachedEnd ? 1_000 : 960);
      view.select("b");
      view.settle();
      view.appendToA(90);
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(reachedEnd ? 1_090 : 960);
      expect(view.liveTailPinned).toBe(reachedEnd);
    });

  it.each([
    { earlier: 20, scrollFirst: false, gesture: "end", expected: 900 },
    { earlier: 20, scrollFirst: true, gesture: "end", expected: 900 },
    { earlier: 40, scrollFirst: false, gesture: "end", expected: 900 },
    { earlier: 40, scrollFirst: true, gesture: "end", expected: 900 },
    { earlier: 20, scrollFirst: false, gesture: "unowned", expected: 820 },
    { earlier: 20, scrollFirst: false, gesture: "late press", expected: 820 },
    { earlier: 20, scrollFirst: false, gesture: "early release", expected: 900 },
    { earlier: 20, scrollFirst: false, gesture: "newer history", expected: 820 },
    { earlier: 20, scrollFirst: false, gesture: "partial", expected: 720 },
    { earlier: 20, scrollFirst: false, gesture: "later move", expected: 720 },
  ])("preserves the reader through an upward correction ($gesture, earlier=$earlier, scrollFirst=$scrollFirst)",
    ({ earlier, scrollFirst, gesture, expected }) => {
      const view = returnToDetachedConversation();
      view.prependToA(100);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      if (gesture === "newer history") view.setHasNewerHistory(true);
      const slot = view.node.querySelector('[data-message-id="message-a"]')!;
      const article = slot.querySelector("article")!;
      if (gesture !== "unowned" && gesture !== "late press") fireEvent.mouseDown(article, { button: 0 });
      view.node.scrollTop = gesture === "partial" ? 800 : 900;
      if (scrollFirst) fireEvent.scroll(view.node);
      view.notifyMeasurement(slot);
      if (gesture === "late press") fireEvent.mouseDown(article, { button: 0 });
      if (gesture === "early release") fireEvent.mouseUp(article, { button: 0 });
      if (gesture === "later move") {
        view.node.scrollTop = 800;
        view.notifyMeasurement(slot);
      }
      view.writes.length = 0;
      view.resizeEarlierSlot(earlier, 0);
      view.settle();
      if (gesture !== "unowned" && gesture !== "early release") fireEvent.mouseUp(article, { button: 0 });
      const follow = gesture === "end" || gesture === "early release";
      if (follow) expect.soft(view.writes.filter((top) => top !== 900)).toEqual([]);
      expect.soft(view.node.scrollTop).toBe(expected);
      expect.soft(view.liveTailPinned).toBe(follow);
      view.select("b");
      view.settle();
      view.appendToA(90);
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(follow ? 990 : expected);
      expect(view.liveTailPinned).toBe(follow);
    });

  for (const order of ["scroll first", "resize first", "departure before scroll"]) {
    it.each([
      { change: "growth below the end", earlier: 100, top: 900, height: 1_190, expected: 1_080, follow: true },
      { change: "end reaches a partial drag", earlier: 100, top: 800, height: 1_000, expected: 800, follow: false },
      { change: "end clamps a partial drag", earlier: 100, top: 800, height: 990, expected: 800, follow: false },
      { change: "clamp above the drag origin", earlier: 300, top: 1_100, height: 1_100, expected: 990, follow: true },
    ])(`preserves a measured drag through $change (${order})`, ({ earlier, top, height, expected, follow }) => {
      const view = returnToDetachedConversation();
      view.prependToA(earlier);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(earlier + 680);
      const slot = view.node.querySelector('[data-message-id="message-a"]')!;
      const article = slot.querySelector("article")!;
      fireEvent.mouseDown(article, { button: 0 });
      view.node.scrollTop = top;
      if (order === "scroll first") fireEvent.scroll(view.node);
      view.notifyMeasurement(slot);
      if (earlier === 300) {
        view.resizeEarlierSlot(100, -200);
      } else {
        view.resizeBeforeMeasurement(height);
        view.notifyMeasurement(slot);
      }
      view.settle(order !== "departure before scroll");
      fireEvent.mouseUp(article, { button: 0 });
      view.select("b");
      view.settle();
      view.appendToA(90);
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(expected);
      expect(view.liveTailPinned).toBe(follow);
    });
  }

  for (const deliverScroll of [true, false]) {
    it.each([
      { action: "release", expected: 890 },
      { action: "late press", expected: 800 },
      { action: "newer history", expected: 800 },
      { action: "later move", expected: 730 },
      { action: "reverse then release", expected: 797 },
      { action: "reverse then release before clamp", expected: 797 },
      { action: "reverse before prepend", expected: 877 },
      { action: "new navigation", expected: 240 },
    ])(`checks the measured end arrival on $action (scroll=${deliverScroll})`,
      ({ action, expected }) => {
        const view = returnToDetachedConversation();
        const slot = view.node.querySelector('[data-message-id="message-a"]')!;
        const article = slot.querySelector("article")!;
        if (action !== "late press") fireEvent.mouseDown(article, { button: 0 });
        view.node.scrollTop = 800;
        view.notifyMeasurement(slot);
        if (action === "release") fireEvent.mouseUp(article, { button: 0 });
        if (action === "late press") fireEvent.mouseDown(article, { button: 0 });
        if (action === "newer history") view.setHasNewerHistory(true);
        if (action === "later move") {
          view.notifyMeasurement(slot);
          view.node.scrollTop = 730;
        }
        if (action === "new navigation") view.jumpToMessage();
        const reversed = action === "reverse then release" || action === "reverse then release before clamp";
        if (reversed) {
          view.node.scrollTop = 797;
          fireEvent.mouseUp(document, { button: 0 });
          if (action === "reverse then release before clamp") view.resizeBeforeMeasurement(990);
        }
        if (action === "reverse before prepend") {
          view.node.scrollTop = 797;
          view.prependToA(80, false);
        }
        if (deliverScroll) fireEvent.scroll(view.node);
        if (action !== "release" && !reversed) fireEvent.mouseUp(article, { button: 0 });
        view.select("b");
        view.settle();
        view.appendToA(90);
        view.select("a");
        view.settle();
        expect(view.node.scrollTop).toBe(expected);
        expect(view.liveTailPinned).toBe(action === "release");
      });
  }

  it.each(["measurement", "prepend"])("retains an unmeasured drag released before a clamp and %s", (after) => {
    const view = returnToDetachedConversation();
    fireEvent.mouseDown(view.node.querySelector("article")!, { button: 0 });
    view.node.scrollTop = 730;
    fireEvent.mouseUp(document, { button: 0 });
    view.resizeBeforeMeasurement(850);
    if (after === "prepend") view.prependToA(80, false);
    else view.notifyMeasurement();
    view.select("b");
    view.settle();
    view.appendToA(90);
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(after === "prepend" ? 810 : 730);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([
    { top: 600, scroll: "before release" },
    { top: 600, scroll: "after release" },
    { top: 620, scroll: "after prepend" },
    { top: 680, scroll: "no travel" },
    { top: 600, scroll: "wheel" },
  ])("keeps the actual input landing across a prepend ($scroll)", ({ top, scroll }) => {
    const view = returnToDetachedConversation();
    const article = view.node.querySelector("article")!;
    if (scroll === "wheel") {
      fireEvent.wheel(article, { deltaY: -80 });
      expect(view.node.scrollTop).toBe(top);
    } else {
      fireEvent.touchStart(article, { touches: [{ clientY: 100 }] });
      fireEvent.touchMove(article, { touches: [{ clientY: 180 }] });
      view.node.scrollTop = top;
      if (scroll === "before release") fireEvent.scroll(view.node);
      fireEvent.touchEnd(article, { touches: [] });
      if (scroll === "after release") fireEvent.scroll(view.node);
    }
    view.prependToA(80);
    expect.soft(view.node.scrollTop).toBe(top + 80);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(top + 80);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -top });
    expect(view.liveTailPinned).toBe(false);
  });

  describe.each([true, false])("pre-touch movement (ordinary=%s)", (ordinary) => {
    it.each([
      { scrollFirst: true, dragged: false },
      { scrollFirst: false, dragged: false },
      { scrollFirst: true, dragged: true },
      { scrollFirst: false, dragged: true },
    ])("only follows motion after contact (scrollFirst=$scrollFirst, dragged=$dragged)", ({ scrollFirst, dragged }) => {
      const view = returnToDetachedConversation(ordinary);
      const article = view.node.querySelector("article")!;
      view.node.scrollTop = dragged ? 730 : 800;
      fireEvent.touchStart(article, { touches: [{ clientY: 100 }] });
      if (dragged) {
        fireEvent.touchMove(article, { touches: [{ clientY: 30 }] });
        view.node.scrollTop = 800;
      }
      if (scrollFirst) fireEvent.scroll(view.node);
      view.select("b");
      view.settle();
      view.appendToA(90);
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(dragged ? 890 : 800);
      expect(view.liveTailPinned).toBe(dragged);
    });
  });

  it.each([
    { prependFirst: true, scrollFirst: true },
    { prependFirst: true, scrollFirst: false },
    { prependFirst: false, scrollFirst: true },
    { prependFirst: false, scrollFirst: false },
    { prependFirst: false, scrollFirst: false, clamp: true },
    { prependFirst: false, scrollFirst: true, clamp: true },
  ])("preserves a descendant drag across a prepend (prependFirst=$prependFirst, scrollFirst=$scrollFirst, clamp=$clamp)", ({
    prependFirst, scrollFirst, clamp,
  }) => {
    const view = returnToDetachedConversation();
    view.node.scrollTop = 800;
    fireEvent.scroll(view.node);
    if (prependFirst) {
      view.prependToA(80, false);
    } else {
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
    }
    const end = prependFirst ? 880 : 800;
    expect(view.node.scrollTop).toBe(end);
    expect(view.liveTailPinned).toBe(false);
    const slot = view.node.querySelector('[data-message-id="message-a"]')!;
    view.node.scrollTop = end - 70;
    view.notifyMeasurement(slot);
    if (clamp) {
      view.resizeBeforeMeasurement(800);
      expect(view.node.scrollTop).toBe(600);
    }
    fireEvent.mouseDown(slot.querySelector("article")!, { button: 0 });
    view.node.scrollTop = clamp ? 400 : end;
    if (scrollFirst) fireEvent.scroll(view.node);
    view.writes.length = 0;
    if (!prependFirst) view.prependToA(80, false);
    if (clamp) {
      expect.soft(view.writes[0]).toBe(480);
      expect.soft(view.node.scrollTop).toBe(480);
    }
    view.select("b");
    fireEvent.mouseUp(window, { button: 0 });
    view.settle();
    view.appendToA(90);
    view.select("a");
    view.settle();
    if (clamp) expect.soft(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -400 });
    expect(view.node.scrollTop).toBe(clamp ? 480 : 970);
    expect(view.liveTailPinned).toBe(!clamp);
  });

  it.each([
    { contact: "mouse", scrollFirst: false },
    { contact: "touch", scrollFirst: false },
    { contact: "pan", scrollFirst: false, fingerY: 100 },
    { contact: "pan", scrollFirst: true, fingerY: 100 },
    { contact: "at limit", scrollFirst: false, fingerY: 80 },
    { contact: "pan after resize", scrollFirst: false, fingerY: 100.25 },
    { contact: "pan with jitter", scrollFirst: false, fingerY: 101 },
    { contact: "rounded limit", scrollFirst: false, fingerY: 80 },
    { contact: "thumb", scrollFirst: false },
    { contact: "thumb", scrollFirst: false, dragTo: 400 },
    { contact: "thumb", scrollFirst: true, dragTo: 400 },
    { contact: "mouse", scrollFirst: true },
    { contact: "mouse", scrollFirst: false, dragTo: 400 },
    { contact: "padding", scrollFirst: false },
    { contact: "padding", scrollFirst: false, dragTo: 400 },
  ])("keeps the reading point at a stationary clamp until a drag ($contact, scrollFirst=$scrollFirst, dragTo=$dragTo)", ({
    contact, scrollFirst, dragTo, fingerY,
  }) => {
    const view = returnToDetachedConversation();
    const article = view.node.querySelector("article")!;
    const rounded = contact === "rounded limit";
    const height = rounded ? vi.spyOn(view.node, "scrollHeight", "get").mockReturnValue(875) : undefined;
    if (rounded) view.resize(874.25, true);
    else if (contact === "padding" || contact === "pan after resize" || contact === "thumb") view.resize(800, true);
    else view.resizeBeforeMeasurement(800);
    const limit = rounded ? 674.25 : 600;
    expect(view.node.scrollTop).toBe(limit);
    const touch = contact === "touch" || fingerY !== undefined;
    if (touch) {
      fireEvent.touchStart(article, { touches: [{ clientX: 80, clientY: 100 }] });
      if (fingerY !== undefined) fireEvent.touchMove(article, { touches: [{ clientX: rounded ? 80 : 20, clientY: fingerY }] });
    } else if (contact === "thumb") {
      Object.defineProperty(view.node, "offsetWidth", { value: view.node.clientWidth + 16 });
      fireEvent.mouseDown(view.node, { button: 0, clientX: 1_008, clientY: 164 });
      if (dragTo === undefined) fireEvent.mouseUp(window, { button: 0 });
    } else fireEvent.mouseDown(contact === "padding" ? view.node : article, { button: 0, clientX: 5 });
    height?.mockRestore();
    if (dragTo !== undefined) view.node.scrollTop = dragTo;
    if (scrollFirst) fireEvent.scroll(view.node);
    view.prependToA(80, false);
    expect.soft(view.node.scrollTop).toBe(80 + (dragTo ?? limit));
    view.select("b");
    if (!touch) fireEvent.mouseUp(window, { button: 0 });
    view.settle();
    view.appendToA(90);
    view.select("a");
    view.settle();
    const depth = dragTo ?? 680;
    expect.soft(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -depth });
    expect(view.node.scrollTop).toBe(80 + depth);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each((["top", "bottom"] as const).flatMap((boundary) => [
    { boundary, gesture: "overlay scrollbar drag" },
    { boundary, gesture: "selection drag" },
    { boundary, gesture: "selection before scroll" },
    { boundary, gesture: "selection before prepend" },
    { boundary, gesture: "held selection" },
    { boundary, gesture: "text click" },
    { boundary, gesture: "padding click" },
  ]))("handles a $gesture during a delayed $boundary jump", async ({ boundary, gesture }) => {
    const view = returnToDetachedConversation();
    Object.defineProperty(view.node, "offsetWidth", { value: view.node.clientWidth });
    const demands: SessionHistoryPageDemand[] = [];
    const remove = addSessionHistoryPageDemandListener((demand) => demands.push(demand));
    try {
      view.requestHistoryBoundary(boundary);
      expect(demands).toHaveLength(1);
      const padding = gesture === "padding click";
      const click = padding || gesture === "text click";
      const target = padding || gesture === "overlay scrollbar drag" ? view.node : view.node.querySelector("article")!;
      fireEvent.mouseDown(target, { button: 0, clientX: padding ? 5 : 996, clientY: 145 });
      if (!click) {
        view.node.scrollTop = 400;
        if (gesture === "selection before prepend") view.prependToA(80, false);
        else if (gesture !== "selection before scroll" && gesture !== "held selection") fireEvent.scroll(view.node);
      }
      if (gesture !== "held selection") fireEvent.mouseUp(document, { button: 0 });
      await act(async () => completeSessionHistoryPageDemand(demands[0]!.requestId, true));
      view.settle();
      if (gesture === "held selection") fireEvent.mouseUp(document, { button: 0 });
      if (click) {
        expect(view.node.scrollTop).toBe(boundary === "top" ? 0 : 800);
        return;
      }
      const expected = gesture === "selection before prepend" ? 480 : 400;
      expect.soft(view.node.scrollTop).toBe(expected);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(expected);
      expect(view.liveTailPinned).toBe(false);
    } finally {
      remove();
    }
  });

  it.each([
    { ordinary: false, observed: "press" },
    { ordinary: true, observed: "press" },
    { ordinary: false, observed: "release" },
    { ordinary: true, observed: "release" },
    { ordinary: false, observed: "touchend" },
    { ordinary: true, observed: "touchend" },
    { ordinary: false, observed: "release before prepend" },
  ])("keeps a stationary clamp across regrowth before tab departure ($observed, ordinary=$ordinary)", ({
    ordinary, observed,
  }) => {
    const view = returnToDetachedConversation(ordinary);
    const article = view.node.querySelector("article")!;
    if (observed === "touchend") fireEvent.touchStart(article, { touches: [{ clientY: 100 }] });
    else if (observed !== "press") fireEvent.mouseDown(article, { button: 0 });
    view.resizeBeforeMeasurement(800);
    if (observed === "press") fireEvent.mouseDown(article, { button: 0 });
    else if (observed === "touchend") fireEvent.touchEnd(article, { touches: [] });
    else fireEvent.mouseUp(document, { button: 0 });
    view.resizeBeforeMeasurement(840);
    expect(view.node.scrollTop).toBe(600);
    const prepend = observed === "release before prepend" ? 80 : 0;
    if (prepend) view.prependToA(prepend, false);
    view.select("b");
    if (observed === "press") fireEvent.mouseUp(window, { button: 0 });
    view.settle();
    view.appendToA(90);
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(680 + prepend);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -680 });
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([false, true])("preserves a partial drag before a prepend clamps the reader (scrollFirst=%s)", (scrollFirst) => {
    const view = returnToDetachedConversation();
    fireEvent.mouseDown(view.node.querySelector("article")!, { button: 0 });
    view.node.scrollTop = 700;
    if (scrollFirst) fireEvent.scroll(view.node);
    // No intervening measurement. The prepend would put the reader at
    // 740, but the new layout can only display the point at 720 for now.
    view.stageHeightOfA(880);
    view.prependToA(40, false);
    expect.soft(view.node.scrollTop).toBe(720);
    view.select("b");
    fireEvent.mouseUp(window, { button: 0 });
    view.settle();
    view.appendToA(90);
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(740);
    expect(view.liveTailPinned).toBe(false);
  });

  function returnToQueuedConversation(reader: string, settled: boolean) {
    const view = renderSwitchingConversation(false, undefined, {
      queued: true, content: <DelegationFanInMessage storageKey={`retry-queue-${reader}`} text={"Report\nResults"} />,
    });
    fireEvent.wheel(view.node, { deltaY: -60 });
    fireEvent.scroll(view.node);
    expect(view.node.scrollTop).toBe(840);
    view.select("b");
    view.settle();
    if (!settled) view.resizeViewport(300);
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(settled ? 840 : 800);
    const page = view.node.querySelector(".session-conversation-page")!;
    const button = view.node.querySelector("button")!;
    return { view, page, button };
  }

  it.each([
    "unchanged", "moved", "clamped again", "settled", "pressed",
  ])("retries a clamped return when only the queue grows (%s)", (reader) => {
    const settled = reader === "settled" || reader === "pressed";
    const { view, page, button } = returnToQueuedConversation(reader, settled);
    if (reader === "clamped again" || settled) {
      view.resizeBeforeMeasurement(1_000);
      if (reader === "pressed") {
        fireEvent.mouseDown(button, { button: 0 });
        fireEvent.mouseUp(button, { button: 0 });
      }
      view.notifyMeasurement(page);
      expect(view.node.scrollTop).toBe(settled ? 800 : 700);
    }
    fireEvent.click(button);
    view.resizeBeforeMeasurement(1_200);
    if (reader === "moved") view.node.scrollTop = 720;
    view.notifyMeasurement(page);
    const expected = reader === "moved" ? 720 : 840;
    expect.soft(view.node.scrollTop).toBe(expected);
    view.settle();
    expect.soft(view.node.scrollTop).toBe(expected);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(expected);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([
    "release at clamp", "release then scroll", "press at clamp", "held through growth", "later movement",
  ])("keeps a measured point clamped before scroll when only the queue grows (%s)", (order) => {
    const { view, page, button } = returnToQueuedConversation(order, true);
    const slot = view.node.querySelector('[data-message-id="message-a"]')!;
    if (order !== "press at clamp") fireEvent.mouseDown(slot.querySelector("article")!, { button: 0 });
    view.node.scrollTop = 870;
    view.notifyMeasurement(slot);
    view.resizeBeforeMeasurement(1_000);
    expect(view.node.scrollTop).toBe(800);
    if (order === "press at clamp") fireEvent.mouseDown(button, { button: 0 });
    if (order !== "held through growth") fireEvent.mouseUp(document, { button: 0 });
    if (order === "release then scroll") fireEvent.scroll(view.node);
    view.notifyMeasurement(page);
    if (order === "later movement") view.node.scrollTop = 720;
    view.resizeBeforeMeasurement(1_200);
    view.notifyMeasurement(page);
    const expected = order === "later movement" ? 720 : 870;
    expect.soft(view.node.scrollTop).toBe(expected);
    if (order === "held through growth") fireEvent.mouseUp(document, { button: 0 });
    view.settle();
    expect.soft(view.node.scrollTop).toBe(expected);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(expected);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([
    { height: 1_100, top: 800, expected: 840, pinned: false },
    { height: 950, top: 750, expected: 880, pinned: true },
    { height: 1_200, top: 900, expected: 940, pinned: false, queued: "before" },
    { height: 1_200, top: 900, expected: 940, pinned: false, queued: "during" },
    { height: 1_200, top: 900, expected: 940, pinned: false, queued: "before measurement" },
    { height: 1_200, top: 900, expected: 940, pinned: false, queued: "before", scrollFirst: true },
    { height: 1_200, top: 1_000, expected: 1_130, pinned: true, queued: "during" },
  ])("uses the latest measured limit for a drag during a prepend (height=$height, top=$top, queue=$queued, scrollFirst=$scrollFirst)", ({
    height, top, expected, pinned, queued, scrollFirst,
  }) => {
    const view = queued ? renderSwitchingConversation(false, undefined, {
      queued: true, content: <DelegationFanInMessage storageKey={`queue-${top}-${queued}-${scrollFirst}`} text={"Report\nResults"} />,
    }) : returnToDetachedConversation();
    if (queued) {
      fireEvent.wheel(view.node, { deltaY: -60 });
      fireEvent.scroll(view.node);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(840);
      fireEvent.click(view.node.querySelector("button")!);
    }
    const press = () => fireEvent.mouseDown(view.node.querySelector("article")!, { button: 0 });
    if (queued !== "before") press();
    view.resizeBeforeMeasurement(height);
    if (queued !== "before measurement") {
      view.notifyMeasurement(queued ? view.node.querySelector(".session-conversation-page")! : undefined);
      view.settle(false);
    }
    if (queued === "before") press();
    view.node.scrollTop = top;
    if (scrollFirst) fireEvent.scroll(view.node);
    view.prependToA(40, false);
    view.select("b");
    fireEvent.mouseUp(window, { button: 0 });
    view.settle();
    view.appendToA(90);
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(expected);
    expect(view.liveTailPinned).toBe(pinned);
  });

  it.each([
    { gesture: "reach end", releaseY: 180, expected: 990 },
    { gesture: "stationary", releaseY: 148, expected: 860 },
    { gesture: "unowned move", releaseY: 148, expected: 900 },
    { gesture: "delivered correction", releaseY: 148, expected: 900 },
    { gesture: "newer correction", releaseY: 180, expected: 900 },
  ])("distinguishes a late thumb move from the earlier row correction ($gesture)", ({
    gesture, releaseY, expected,
  }) => {
    const view = returnToDetachedConversation();
    view.prependToA(100);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(780);
    Object.defineProperty(view.node, "offsetWidth", { value: view.node.clientWidth + 16 });
    fireEvent.mouseDown(view.node, { button: 0, clientX: 1_008, clientY: 148 });
    view.resizeEarlierSlot(180, 0);
    expect(view.node.scrollTop).toBe(860);
    if (gesture === "delivered correction") fireEvent.scroll(view.node);
    fireEvent.mouseUp(document, { button: 0, clientX: 1_008, clientY: releaseY });
    if (gesture === "newer correction") view.resizeEarlierSlot(220, 0);
    else if (gesture !== "stationary") view.node.scrollTop = 900;
    fireEvent.scroll(view.node);
    expect.soft(view.liveTailPinned).toBe(gesture === "reach end");
    view.select("b");
    view.settle();
    view.appendToA(90);
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(expected);
    expect(view.liveTailPinned).toBe(gesture === "reach end");
  });

  describe.each([true, false])("pointer handoff (ordinary=%s)", (ordinary) => {
    it.each([
      { correction: "unchanged", releaseY: 145, follow: true },
      { correction: "while held", releaseY: 100, follow: false },
      { correction: "while held", releaseY: 145, follow: true },
      { correction: "repeated before scroll", releaseY: 145, follow: true },
      { correction: "after release", releaseY: 145, follow: false },
    ])("separates late thumb movement from an image retry ($correction, y=$releaseY)", ({
      correction, releaseY, follow,
    }) => {
      const { view, finish } = returnToLoadingImage(ordinary, 90);
      expect(view.node.scrollTop).toBe(100);
      Object.defineProperty(view.node, "offsetWidth", { value: view.node.clientWidth + 16 });
      fireEvent.mouseDown(view.node, { button: 0, clientX: 1_008, clientY: 100 });
      if (correction === "while held") view.resize(570, false);
      if (correction === "repeated before scroll") {
        view.resizeBeforeMeasurement(570);
        view.notifyMeasurement();
        expect(view.node.scrollTop).toBe(280);
      }
      fireEvent.mouseUp(document, { button: 0, clientX: 1_008, clientY: releaseY });
      if (correction === "repeated before scroll") view.notifyMeasurement();
      if (correction === "unchanged") view.setHasNewerHistory(false);
      if (correction === "after release") {
        view.resizeBeforeMeasurement(570);
        view.notifyMeasurement();
      }
      expect(view.node.scrollTop).toBe(correction === "unchanged" ? 100 : 280);
      const end = view.node.scrollHeight - view.node.clientHeight;
      view.node.scrollTop = end;
      fireEvent.scroll(view.node);
      expect.soft(view.liveTailPinned).toBe(follow);
      finish();
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(follow ? 890 : end);
      expect(view.liveTailPinned).toBe(follow);
    });

    it.each([
      { gesture: "reverse", releaseY: 134, expected: 595 },
      { gesture: "reach end", releaseY: 168, expected: 890 },
      { gesture: "stationary", releaseY: 148, expected: 800 },
      { gesture: "stationary after clamp", releaseY: 148, expected: 640 },
      { gesture: "later frame", releaseY: 168, expected: 800 },
    ])("recognizes the thumb position delivered after mouseup ($gesture)", ({ gesture, releaseY, expected }) => {
      const view = returnToDetachedConversation(ordinary);
      Object.defineProperty(view.node, "offsetWidth", { value: view.node.clientWidth + 16 });
      fireEvent.mouseDown(view.node, { button: 0, clientX: 1_008, clientY: 148 });
      if (gesture === "reverse") {
        view.node.scrollTop = 800;
        fireEvent.scroll(view.node);
        expect(view.liveTailPinned).toBe(true);
      } else if (gesture === "stationary after clamp") {
        view.resizeBeforeMeasurement(800);
        fireEvent.scroll(view.node);
        view.resizeBeforeMeasurement(840);
      }
      fireEvent.mouseUp(document, { button: 0, clientX: 1_008, clientY: releaseY });
      if (gesture === "later frame") view.settle();
      view.node.scrollTop = gesture === "reverse" ? 595 : view.node.scrollHeight - view.node.clientHeight;
      fireEvent.scroll(view.node);
      view.select("b");
      view.settle();
      view.appendToA(90);
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(expected);
      expect(view.liveTailPinned).toBe(gesture === "reach end");
    });

    it.each([
      { order: "release then departure", top: 600 },
      { order: "release then scroll", top: 600 },
      { order: "scroll then release", top: 797 },
      { order: "new stationary press", top: 600, follow: 890 },
      { order: "shrink then reverse", shrink: true, top: 600 },
      { order: "shrink without moving", shrink: true, follow: 840 },
    ])("keeps the final direction after reaching the tail ($order)", ({ order, top, shrink, follow }) => {
      const view = returnToDetachedConversation(ordinary);
      const article = view.node.querySelector("article")!;
      fireEvent.mouseDown(article, { button: 0 });
      view.node.scrollTop = 800;
      fireEvent.scroll(view.node);
      expect(view.liveTailPinned).toBe(true);
      if (order === "new stationary press") fireEvent.mouseUp(document, { button: 0 });
      if (shrink) view.resizeBeforeMeasurement(950);
      if (top !== undefined) view.node.scrollTop = top;
      if (order === "scroll then release") fireEvent.scroll(view.node);
      if (order === "new stationary press") fireEvent.mouseDown(article, { button: 0 });
      fireEvent.mouseUp(document, { button: 0 });
      if (order === "release then scroll") fireEvent.scroll(view.node);
      view.select("b");
      view.settle();
      view.appendToA(90);
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(follow ?? top);
      expect(view.liveTailPinned).toBe(follow !== undefined);
    });

    for (const scrollFirst of [true, false]) {
      it.each([
        { measured: 800, pressed: 800, article: false },
        { measured: 730, pressed: 730, article: false },
        { measured: 730, pressed: 800, article: false },
        { measured: null, pressed: 800, article: false },
        { measured: null, pressed: 800, article: true },
        { measured: null, pressed: 680, article: true, release: true },
        { measured: 800, pressed: 750, article: true },
        { measured: 800, pressed: 680, article: true },
        { measured: 800, pressed: 680, article: false },
      ])(
        `only follows a new drag (scrollFirst=${scrollFirst}, measured=$measured, pressed=$pressed, article=$article)`,
        ({ measured, pressed, article, release }) => {
          const view = returnToDetachedConversation(ordinary);
          if (measured !== null) {
            view.node.scrollTop = measured;
            view.notifyMeasurement();
          }
          view.node.scrollTop = pressed;
          const target = article ? view.node.querySelector("article")! : view.node;
          fireEvent.mouseDown(target, { button: 0, clientX: 5 });
          const dragged = pressed < 800;
          if (dragged) view.node.scrollTop = 800;
          if (release) fireEvent.mouseUp(document, { button: 0 });
          if (scrollFirst) fireEvent.scroll(view.node);
          view.select("b");
          if (!release) fireEvent.mouseUp(window, { button: 0 });
          view.settle();
          view.appendToA(90);
          view.select("a");
          view.settle();
          expect(view.node.scrollTop).toBe(dragged ? 890 : 800);
          expect(view.liveTailPinned).toBe(dragged);
        },
      );
    }
  });

  it.each(["departure", "scroll", "regrow", "later move", "release before regrowth"])(
    "keeps the measured reading point when a clamp precedes the next resize callback (%s)", (order) => {
      const view = returnToDetachedConversation();
      view.prependToA(100);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(780);
      const slot = view.node.querySelector('[data-message-id="message-a"]')!;
      const article = slot.querySelector("article")!;
      fireEvent.mouseDown(article, { button: 0 });
      view.node.scrollTop = 800;
      view.notifyMeasurement(slot);
      view.resizeBeforeMeasurement(990);
      expect(view.node.scrollTop).toBe(790);
      if (order === "release before regrowth") {
        fireEvent.mouseUp(document, { button: 0 });
        view.resizeBeforeMeasurement(1_100);
      } else if (order !== "departure") fireEvent.scroll(view.node);
      if (order === "later move") view.node.scrollTop = 720;
      if (order === "regrow") {
        view.resize(1_100, false);
        expect.soft(view.node.scrollTop).toBe(800);
      }
      view.select("b");
      fireEvent.mouseUp(window, { button: 0 });
      view.settle();
      view.appendToA(90);
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(order === "later move" ? 720 : 800);
      expect(view.liveTailPinned).toBe(false);
    },
  );

  it.each([true, false])("checks a measured end arrival against movement before a prepend (moved=%s)", (moved) => {
    const view = returnToDetachedConversation();
    const slot = view.node.querySelector('[data-message-id="message-a"]')!;
    const article = slot.querySelector("article")!;
    fireEvent.mouseDown(article, { button: 0 });
    view.node.scrollTop = 800;
    view.notifyMeasurement(slot);
    if (moved) view.node.scrollTop = 730;
    view.prependToA(80, false);
    expect(view.node.scrollTop).toBe(moved ? 810 : 880);
    fireEvent.scroll(view.node);
    fireEvent.mouseUp(article, { button: 0 });
    expect(view.liveTailPinned).toBe(!moved);
    view.select("b");
    view.settle();
    view.appendToA(90);
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(moved ? 810 : 970);
    expect(view.liveTailPinned).toBe(!moved);
  });

  it.each([
    { order: "departure" },
    { order: "scroll first", scrollFirst: true },
    { order: "scroll after" },
    { order: "regrow", regrow: true },
    { order: "moved before" },
    { order: "moved after" },
    { order: "already clamped", clamped: true },
    { order: "delivered then clamped", scrollFirst: true, clamped: true },
    { order: "delivered then clamped and regrown", scrollFirst: true, clamped: true, regrow: true },
  ])(
    "keeps a measured partial drag across a clamped prepend ($order)", ({ order, scrollFirst, clamped, regrow }) => {
      const view = returnToDetachedConversation(false, undefined, { withHistory: clamped });
      const slot = view.node.querySelector('[data-message-id="message-a"]')!;
      fireEvent.mouseDown(slot.querySelector("article")!, { button: 0 });
      view.node.scrollTop = 700;
      view.notifyMeasurement(slot);
      if (scrollFirst) fireEvent.scroll(view.node);
      if (order === "moved before") view.node.scrollTop = 610;
      // The prepend and shorter card commit together. Restoring the
      // measured depth requires 740, but the new limit is 690 or 700.
      view.stageHeightOfA(clamped ? 850 : 860);
      view.prependToA(40, false);
      expect.soft(view.node.scrollTop).toBe(order === "moved before" ? 650 : clamped ? 690 : 700);
      if (order === "scroll after") fireEvent.scroll(view.node);
      if (order === "moved after") view.node.scrollTop = 620;
      if (regrow) {
        view.resize(1_000, false);
        expect.soft(view.node.scrollTop).toBe(740);
      }
      view.select("b");
      fireEvent.mouseUp(window, { button: 0 });
      view.settle();
      view.appendToA(90);
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(order === "moved before" ? 650 : order === "moved after" ? 620 : 740);
      expect(view.liveTailPinned).toBe(false);
    },
  );

  it("keeps the restored offset through successive fractional page refinements", () => {
    const view = returnToDetachedConversation(false);
    view.prependToA(100);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    const slot = view.node.querySelector('[data-message-id="message-a"]')!;
    const offset = slot.getBoundingClientRect().top;
    view.writes.length = 0;
    view.resizeEarlierSlot(100.375, 1);
    view.settle(false);
    expect(view.writes).toEqual([]);
    view.resizeEarlierSlot(100.75, 1);
    expect(slot.getBoundingClientRect().top).toBe(offset);
    view.settle();
    expect(slot.getBoundingClientRect().top).toBe(offset);
  });

  describe.each([true, false])("departure before resize (ordinary=%s)", (ordinary) => {
    it.each([false, true])("ignores the queued return scroll before measuring an earlier row (settled=%s)", (settled) => {
      const view = returnToDetachedConversation(ordinary);
      view.prependToA(100);
      view.node.scrollTop = 780;
      fireEvent.scroll(view.node);
      view.select("b");
      view.settle();
      view.select("a");
      if (settled) view.settle();
      expect(view.node.scrollTop).toBe(780);
      view.resizeEarlierSlot(900, 800, () => fireEvent.scroll(view.node));
      expect.soft(view.node.scrollTop).toBe(1_580);
      view.settle();
      expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -680 });
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(1_580);
      expect(view.liveTailPinned).toBe(false);
    });

    it.each([false, true])("keeps the reading point unless the reader moved (moved=%s)", (moved) => {
      const view = returnToDetachedConversation(ordinary);
      view.prependToA(100);
      view.node.scrollTop = 780;
      fireEvent.scroll(view.node);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -680 });
      view.resizeEarlierSlot(900, 800, () => {
        if (moved) view.node.scrollTop = 779;
        view.select("b");
      });
      view.settle();
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(moved ? 779 : 1_580);
      expect(view.saved.anchor?.messageId).toBe(moved ? "older" : "message-a");
      expect(view.liveTailPinned).toBe(false);
    });
  });

  it.each([
    { change: "resize", scrollFirst: false },
    { change: "resize", scrollFirst: true },
    { change: "prepend", scrollFirst: false },
    { change: "prepend", scrollFirst: true },
  ])("keeps a move back to the old top after a settled list correction ($change, scroll first=$scrollFirst)", ({ change, scrollFirst }) => {
    const view = returnToDetachedConversation(false);
    if (change === "resize") {
      view.prependToA(100);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
    }
    const priorTop = view.node.scrollTop;
    expect(priorTop).toBe(change === "resize" ? 780 : 680);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -680 });

    if (change === "resize") view.resizeEarlierSlot(900, 800);
    else view.prependToA(900, false);
    expect(view.node.scrollTop).toBe(1_580);
    // The browser can coalesce our correction with a newer scrollbar move.
    view.node.scrollTop = priorTop;
    if (scrollFirst) fireEvent.scroll(view.node);
    view.select("b");
    view.settle();
    view.select("a");
    expect.soft(view.node.scrollTop).toBe(priorTop);
    view.settle();
    expect(view.node.scrollTop).toBe(priorTop);
    expect(view.saved.anchor).toEqual({ messageId: "older", viewportOffsetPx: -priorTop });
    expect(view.liveTailPinned).toBe(false);
  });

  describe.each([false, true])("navigation before a list correction (scroll first=%s)", (scrollFirst) => {
    function checkReturn(view: ReturnType<typeof renderSwitchingConversation>, top: number, depth: number) {
      expect(view.node.scrollTop).toBe(top);
      if (scrollFirst) fireEvent.scroll(view.node);
      view.select("b");
      view.settle();
      view.select("a");
      expect.soft(view.node.scrollTop).toBe(top);
      view.settle();
      expect(view.node.scrollTop).toBe(top);
      expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -depth });
      expect(view.liveTailPinned).toBe(false);
    }

    it.each(["prepend", "resize"])("keeps a jump within the same message through a %s", (change) => {
      const view = returnToDetachedConversation(false);
      if (change === "resize") view.prependToA(100);
      view.jumpToMessage();
      expect(view.node.scrollTop).toBe(change === "resize" ? 340 : 240);
      if (change === "resize") view.resizeEarlierSlot(900, 800);
      else view.prependToA(80, false);
      checkReturn(view, change === "resize" ? 1_140 : 320, 240);
    });

    it("keeps a jump when the prepend mounts a new page for the reader", () => {
      const view = returnToDetachedConversation(false);
      view.jumpToMessage();
      // The newly mounted page puts the reader back at the old numeric top.
      view.prependToA(440, false, 8);
      checkReturn(view, 680, 240);
    });

    it("keeps a move exactly offset by prepended history", () => {
      const view = returnToDetachedConversation(false);
      view.node.scrollTop = 600;
      view.prependToA(80, false);
      checkReturn(view, 680, 600);
    });

    it("compensates a prepend after a jump followed by pointer movement", () => {
      const view = returnToDetachedConversation(false);
      view.jumpToMessage();
      expect(view.node.scrollTop).toBe(240);
      fireEvent.mouseDown(view.node, { button: 0 });
      view.node.scrollTop = 230;
      view.writes.length = 0;
      view.prependToA(80, false);
      fireEvent.mouseUp(view.node, { button: 0 });
      expect.soft(view.writes.every((top) => top === 310)).toBe(true);
      checkReturn(view, 310, 230);
    });

    it.each([false, true])("compensates a prepend after a measurement beats native scroll (reload=%s)", (reload) => {
      const view = returnToDetachedConversation(false);
      if (reload) {
        const card = view.node.querySelector("article")!;
        card.setAttribute("data-deferred-content-pending", "true");
        view.resize(900, false);
        card.removeAttribute("data-deferred-content-pending");
      }
      view.node.scrollTop = 600;
      view.resizeBeforeMeasurement(1_001);
      view.notifyMeasurement();
      view.writes.length = 0;
      view.prependToA(80, false);
      expect.soft(view.writes.every((top) => top === 680)).toBe(true);
      checkReturn(view, 680, 600);
    });

    it("keeps a move before a prepend remounts the reader on another page", () => {
      const view = returnToDetachedConversation(false);
      view.node.scrollTop = 240;
      view.prependToA(440, false, 8);
      checkReturn(view, 680, 240);
    });

    it.each([
      { ordinary: false, growth: 1 },
      { ordinary: false, growth: 0.25 },
      { ordinary: true, growth: 1 },
      { ordinary: true, growth: 0.25 },
    ])("adjusts the newly measured reading point when an earlier row grows before scroll (ordinary=$ordinary, growth=$growth)", ({ ordinary, growth }) => {
      const view = ordinary ? returnToShortConversation() : returnToDetachedConversation(false);
      if (!ordinary) view.prependToA(100);
      expect(view.node.scrollTop).toBe(780);
      view.node.scrollTop = 700;
      view.writes.length = 0;
      view.resizeBeforeMeasurement(view.node.scrollHeight + growth);
      view.notifyMeasurement(ordinary ? undefined : view.node.querySelector('[data-message-id="message-a"]')!);
      expect(view.writes).toEqual([]);
      view.resizeEarlierSlot(180, 80);
      expect.soft(view.writes.every((top) => top === 780)).toBe(true);
      checkReturn(view, 780, 600);
    });

    it("counts a touch movement once when history arrives before scroll", () => {
      const view = returnToDetachedConversation(false);
      view.node.scrollTop = 690;
      fireEvent.touchStart(view.node, { touches: [{ clientY: 100 }] });
      fireEvent.touchMove(view.node, { touches: [{ clientY: 90 }] });
      view.writes.length = 0;
      view.prependToA(80, false);
      fireEvent.touchEnd(view.node, { touches: [] });
      expect.soft(view.writes.every((top) => top === 770)).toBe(true);
      checkReturn(view, 770, 690);
    });

    it.each(["prepend", "scroll", "resize"])("keeps the latest movement when scroll events coalesce around a measurement (%s first)", (first) => {
      const view = returnToDetachedConversation(false);
      view.node.scrollTop = 600;
      view.resizeBeforeMeasurement(1_001);
      view.notifyMeasurement();
      view.node.scrollTop = 680;
      view.writes.length = 0;
      if (first === "scroll") fireEvent.scroll(view.node);
      if (first === "resize") {
        view.resizeBeforeMeasurement(1_002);
        view.notifyMeasurement();
      }
      view.prependToA(80, false);
      expect.soft(view.writes.every((top) => top === 760)).toBe(true);
      checkReturn(view, 760, 680);
    });

    it("keeps a move exactly offset by prepended history during image loading", () => {
      const { view, finish } = returnToLoadingImage(false, 1_000);
      expect(view.node.scrollTop).toBe(100);
      view.node.scrollTop = 20;
      view.prependToA(80, false);
      checkReturn(view, 100, 20);
      finish(1_080);
      expect(view.node.scrollTop).toBe(100);
    });
  });

  it.each([false, true])("retains missing rows across a correction to a temporary window (scroll first=%s)", (deliverScroll) => {
    const view = returnToDetachedConversation(false);
    view.prependToA(100);
    view.select("b");
    view.settle();
    const publishRows = view.deferInactiveRows(true);
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(780);
    view.resizeEarlierSlot(300, 200);
    view.settle(deliverScroll);
    expect.soft(view.node.scrollTop).toBe(980);
    expect.soft(view.saved.anchor?.messageId).toBe("message-a");
    view.select("b");
    view.settle();
    publishRows();
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(780);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -680 });
    expect(view.liveTailPinned).toBe(false);
  });

  function panInsideMessage(node: HTMLElement, atEdge?: () => void) {
    const inner = node.querySelector("article")!;
    inner.style.overflowY = "auto";
    Object.defineProperties(inner, { clientHeight: { value: 150 }, scrollHeight: { value: 500 } });
    inner.scrollTop = 100;
    fireEvent.touchStart(inner, { touches: [{ clientX: 80, clientY: 100 }] });
    fireEvent.touchMove(inner, { touches: [{ clientX: 80, clientY: 130 }] });
    inner.scrollTop = 70;
    fireEvent.scroll(inner);
    if (atEdge) {
      inner.scrollTop = 0;
      fireEvent.scroll(inner);
      fireEvent.touchMove(inner, { touches: [{ clientX: 80, clientY: 203 }] });
      atEdge();
    }
    fireEvent.touchEnd(inner, { touches: [] });
  }

  function panAcrossMessage(node: HTMLElement, reverse = false, beforeRelease?: () => void) {
    const article = node.querySelector("article")!;
    fireEvent.touchStart(article, { touches: [{ clientX: 80, clientY: 100 }] });
    fireEvent.touchMove(article, { touches: [{ clientX: 20, clientY: reverse ? 100 : 101 }] });
    fireEvent.touchMove(article, { touches: [{ clientX: reverse ? 80 : 20, clientY: reverse ? 101 : 100 }] });
    beforeRelease?.();
    fireEvent.touchEnd(article, { touches: [] });
  }

  it.each([
    { order: "prepend first", moved: false },
    { order: "touch pan", moved: false },
    { order: "reverse pan", moved: false },
    { order: "nested pan", moved: false },
    { order: "touch pan", moved: true },
    { order: "before settle", moved: false },
    { order: "no resize", moved: false },
    { order: "viewport clamp", moved: false },
    { order: "viewport clamp", moved: true },
    { order: "scroll first", moved: true },
    { order: "prepend first", moved: true },
    { order: "departure first", moved: true },
    { order: "no resize", moved: true },
    { order: "before settle", moved: true },
  ])(
    "honors the latest reading point when a prepend restores a missing row ($order, moved=$moved)", ({ order, moved }) => {
      const view = returnToDetachedConversation();
      view.select("b");
      view.settle();
      view.appendToA(1_000);
      const publish = view.deferUntilPrepend();
      view.select("a");
      if (order !== "before settle") view.settle();
      if (order === "viewport clamp") view.resizeViewport(350, false);
      else if (!["before settle", "no resize", "touch pan", "reverse pan", "nested pan"].includes(order)) view.resizeViewport(201);
      expect(view.node.scrollTop).toBe(order === "viewport clamp" ? 650 : 680);
      if (order === "touch pan" || order === "reverse pan") panAcrossMessage(view.node, order === "reverse pan");
      if (order === "nested pan") panInsideMessage(view.node);
      if (moved) view.node.scrollTop = 600;
      if (order === "scroll first") fireEvent.scroll(view.node);
      view.writes.length = 0;
      publish();
      view.settle(order !== "departure first");
      const top = moved ? 1_600 : 680;
      const anchor = moved
        ? { messageId: "incoming", viewportOffsetPx: -600 }
        : { messageId: "message-a", viewportOffsetPx: -680 };
      expect.soft(view.writes.filter((value) => value !== top)).toEqual([]);
      expect.soft(view.node.scrollTop).toBe(top);
      expect.soft(view.saved.anchor).toEqual(anchor);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(top);
      expect(view.saved.anchor).toEqual(anchor);
      expect(view.liveTailPinned).toBe(false);
    },
  );

  it.each(["stationary", "move", "scroll first", "drag", "unowned"])(
    "keeps the chosen row across consecutive measurements while history is missing (%s)", (action) => {
      const view = returnToDetachedConversation();
      view.prependToA(100);
      view.select("b");
      view.settle();
      view.appendToA(1_000);
      const publish = view.deferInactiveRows(true);
      view.select("a");
      view.settle();
      view.resizeViewport(201);
      expect(view.node.scrollTop).toBe(780);
      const atEnd = action === "drag" || action === "unowned";
      const article = view.node.querySelector("article")!;
      if (action === "drag") fireEvent.mouseDown(article, { button: 0 });
      view.resizeBeforeMeasurement(2_100.25);
      if (action !== "stationary") view.node.scrollTop = atEnd ? 1_899.25 : 1_300.25;
      if (action === "scroll first") fireEvent.scroll(view.node);
      view.writes.length = 0;
      view.notifyMeasurement(view.node.querySelector('[data-message-id="other-a"]')!);
      view.resizeEarlierSlot(180, 80);
      // An already delivered native scroll batches measurements into a frame.
      if (action === "scroll first") view.settle(false);
      const corrected = action === "stationary" ? 860 : atEnd ? 1_979.25 : 1_380.25;
      expect.soft(view.writes.every((value) => value === corrected)).toBe(true);
      expect.soft(view.node.scrollTop).toBe(corrected);
      if (action === "drag") fireEvent.mouseUp(article, { button: 0 });
      view.select("b");
      view.settle();
      publish();
      view.select("a");
      view.settle();
      expect.soft(view.liveTailPinned).toBe(action === "drag");
      expect(view.node.scrollTop).toBe(action === "stationary" ? 780 : atEnd ? 1_899 : 1_300);
      if (action === "move") expect(view.saved.anchor).toEqual({ messageId: "incoming", viewportOffsetPx: -200 });
    },
  );

  it.each(["stationary", "move", "drag", "unowned"])(
    "reconciles a new history page with a missing row before scroll delivery (%s)", (action) => {
      const view = returnToDetachedConversation();
      view.prependToA(70, true, 7);
      view.select("b");
      view.settle();
      view.appendToA(1_000);
      const publish = view.deferUntilPrepend();
      view.select("a");
      view.settle();
      view.resizeViewport(201);
      expect(view.node.scrollTop).toBe(750);
      const article = view.node.querySelector("article")!;
      if (action === "drag") fireEvent.mouseDown(article, { button: 0 });
      if (action !== "stationary") view.node.scrollTop = action === "move" ? 600 : 799;
      view.writes.length = 0;
      publish();
      view.settle(false);
      const expected = action === "stationary" ? 750 : action === "move" ? 1_670 : 1_869;
      expect.soft(view.node.scrollTop).toBe(expected);
      expect.soft(view.writes.every((value) => value === expected)).toBe(true);
      fireEvent.scroll(view.node);
      if (action === "drag") fireEvent.mouseUp(article, { button: 0 });
      expect.soft(view.liveTailPinned).toBe(action === "drag");
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(expected);
      expect(view.liveTailPinned).toBe(action === "drag");
    },
  );

  function returnToShortConversation() {
    const view = renderSwitchingConversation("auto");
    fireEvent.wheel(view.node, { deltaY: 780 - view.node.scrollTop });
    fireEvent.scroll(view.node);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(view.node.querySelectorAll(".message-slot")).toHaveLength(29);
    expect(view.node.scrollTop).toBe(780);
    return view;
  }

  describe.each([false, true])("waiting for missing rows (ordinary=%s)", (ordinary) => {
    it.each(["stationary", "pan", "scroll", "rows", "retry", "early scroll", "departure"])(
      "respects a native jump (%s first)", (first) => {
        const view = ordinary ? returnToShortConversation() : returnToDetachedConversation();
        if (!ordinary) view.prependToA(100);
        view.select("b");
        view.settle();
        const publish = view.deferInactiveRows(true);
        view.select("a");
        if (first !== "retry" && first !== "early scroll") view.settle();
        expect(view.node.scrollTop).toBe(780);
        const stationary = first === "stationary" || first === "pan";
        if (first === "pan") panAcrossMessage(view.node);
        if (!stationary) view.node.scrollTop = 0;
        view.writes.length = 0;
        if (first === "scroll" || first === "early scroll") fireEvent.scroll(view.node);
        if (first === "retry" || first === "early scroll") view.settle(false);
        if (first === "departure") {
          view.select("b");
          view.settle();
          view.writes.length = 0;
        }
        publish();
        if (first === "departure") view.select("a");
        view.settle();
        const expected = stationary ? 780 : 0;
        expect.soft(view.writes.every((top) => top === expected)).toBe(true);
        expect(view.node.scrollTop).toBe(expected);
        expect(view.saved.anchor?.messageId).toBe(stationary ? "message-a" : "older");
        expect(view.liveTailPinned).toBe(false);
      },
    );

    it.each(["scroll", "measurement", "both", "move"])(
      "distinguishes a clamp from later navigation (%s)", (first) => {
        const view = returnToDetachedConversation(ordinary);
        view.select("b");
        view.settle();
        const publish = view.deferInactiveRows(true);
        view.select("a");
        view.settle();
        expect(view.node.scrollTop).toBe(680);
        view.resizeBeforeMeasurement(500);
        if (first !== "measurement") fireEvent.scroll(view.node);
        if (first !== "scroll") view.notifyMeasurement();
        expect(view.node.scrollTop).toBe(300);
        if (first === "move") view.node.scrollTop = 290;
        view.writes.length = 0;
        publish();
        view.settle();
        const expected = first === "move" ? 290 : 680;
        expect.soft(view.writes.every((top) => top === expected)).toBe(true);
        expect(view.node.scrollTop).toBe(expected);
        expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -expected });
        expect(view.liveTailPinned).toBe(false);
      },
    );
  });

  it.each(["viewport", "prefix", "prefix before scroll", "outgoing prefix"])("retains the saved row after a passive %s change", (change) => {
    const view = returnToShortConversation();
    view.select("b");
    view.settle();
    const publish = view.deferInactiveRows(true);
    if (change === "outgoing prefix") {
      view.node.scrollTop = 400;
      markMessageStackVirtualizerPositionCorrection(view.node, view.node.scrollTop);
    }
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(780);
    expect(view.saved.anchor?.messageId).toBe("message-a");
    if (change === "viewport") {
      view.resizeViewport(3_100);
      view.resizeViewport(200);
    } else if (change !== "outgoing prefix") {
      view.node.scrollTop = 700;
      markMessageStackVirtualizerPositionCorrection(view.node, view.node.scrollTop);
      if (change === "prefix") fireEvent.scroll(view.node);
    }
    expect(view.node.scrollTop).toBe(change === "outgoing prefix" ? 780 : 700);
    view.writes.length = 0;
    publish();
    view.settle();
    expect.soft(view.writes.every((top) => top === 780)).toBe(true);
    expect(view.node.scrollTop).toBe(780);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -680 });
    expect(view.liveTailPinned).toBe(false);
  });

  it("retains the requested depth when a provisional landing replaces a prefix correction", () => {
    const { view, finish } = returnToLoadingImage(true, 1_000);
    view.node.scrollTop = 200;
    markMessageStackVirtualizerPositionCorrection(view.node, view.node.scrollTop);
    view.notifyMeasurement();
    expect(view.node.scrollTop).toBe(100);
    finish();
    expect(view.node.scrollTop).toBe(680);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -680 });
  });

  it("restores a detached point when the rows arrive after activation", () => {
    const view = renderSwitchingConversation("auto");
    fireEvent.wheel(view.node, { deltaY: 780 - view.node.scrollTop });
    fireEvent.scroll(view.node);
    view.select("b");
    view.settle();
    view.appendToA(100);
    const publishRows = view.deferInactiveRows();
    view.select("a");
    expect(view.node.scrollTop).toBe(0);
    expect(view.node.querySelector(".message-slot")).toBeNull();
    publishRows();
    expect(view.node.querySelector(".virtualized-message-list")).not.toBeNull();
    expect.soft(view.node.scrollTop).toBe(780);
    view.settle();
    expect(view.node.scrollTop).toBe(780);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -680 });
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([
    { virtualShift: 0, start: 3_600 },
    { virtualShift: -80, start: 3_600 },
    { virtualShift: -80, start: 3_550 },
  ])("keeps a drag from $start when the 30th message shifts rows by $virtualShift px", ({ virtualShift, start }) => {
    const view = renderSwitchingConversation("auto", undefined, undefined, { virtualShift });
    if (start < 3_600) {
      fireEvent.wheel(view.node, { deltaY: start - view.node.scrollTop });
      fireEvent.scroll(view.node);
    }
    expect(view.node.scrollTop).toBe(start);
    fireEvent.mouseDown(view.node.querySelector('[data-message-id="later-25"] article')!);
    view.node.scrollTop = start - 3;
    const offset = view.node.querySelector('[data-message-id="later-24"]')!.getBoundingClientRect().top;
    const expectedTop = view.node.scrollTop + virtualShift;
    view.writes.length = 0;
    view.appendToA(100, undefined, false);
    expect(view.node.querySelector(".virtualized-message-list")).not.toBeNull();
    expect.soft(view.writes.filter((top) => top !== expectedTop)).toEqual([]);
    expect.soft(view.node.scrollTop).toBe(expectedTop);
    fireEvent.mouseUp(document);
    fireEvent.scroll(view.node);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(expectedTop);
    expect(view.saved.anchor).toEqual({ messageId: "later-24", viewportOffsetPx: offset });
    expect(view.liveTailPinned).toBe(false);
  });

  it("keeps following the tail through the switch from 29 to 30 messages", () => {
    const view = renderSwitchingConversation("auto");
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    view.appendToA(100, undefined, false);
    expect(view.node.querySelector(".virtualized-message-list")).not.toBeNull();
    expect(view.liveTailPinned).toBe(true);
    expect(view.node.scrollTop).toBe(view.node.scrollHeight - view.node.clientHeight);
  });

  it.each([false, true])("keeps the reader through the switch from 29 to 30 messages (moved=%s)", (moved) => {
    const view = renderSwitchingConversation("auto");
    fireEvent.wheel(view.node, { deltaY: 140 - view.node.scrollTop });
    fireEvent.scroll(view.node);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(view.node.querySelectorAll(".message-slot")).toHaveLength(29);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -40 });
    if (moved) view.node.scrollTop = 139;
    // The short and virtualized lists use different gaps. Publish the new
    // row before the change to the preceding extent has been measured.
    view.resizeEarlierSlot(101, 1, () => view.appendToA(100, undefined, false));
    const slot = view.node.querySelector('.virtualized-message-slot[data-message-id="message-a"]')!;
    const offset = moved ? -38 : -40;
    expect(slot.getBoundingClientRect().top).toBe(offset);
    view.resizeEarlierSlot(181, 0);
    expect.soft(slot.getBoundingClientRect().top).toBe(offset);
    view.settle(false);
    expect(slot.getBoundingClientRect().top).toBe(offset);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(181 - offset);
    expect(view.liveTailPinned).toBe(false);
  });

  describe.each([true, false])("passive bottom clamp (ordinary=%s)", (ordinary) => {
    it.each([
      { first: "scroll", top: 780 },
      { first: "measurement", top: 780 },
      { first: "departure", top: 780 },
      { first: "move", top: 899 },
      { first: "move", top: 899.25 },
    ])(
      "keeps the reading point at $top when an earlier slot shrinks before $first", ({ first, top }) => {
        const view = returnToDetachedConversation(ordinary);
        view.prependToA(300);
        view.node.scrollTop = 980;
        fireEvent.scroll(view.node);
        view.select("b");
        view.settle();
        view.select("a");
        view.settle();
        expect(view.node.scrollTop).toBe(980);
        view.writes.length = 0;
        view.resizeEarlierSlot(100, -200, () => {
          expect(view.node.scrollTop).toBe(900);
          if (first === "scroll") fireEvent.scroll(view.node);
          if (first === "departure") view.select("b");
          if (first === "move") view.node.scrollTop = top;
        });
        if (first === "departure") {
          view.settle();
          view.select("a");
        } else {
          expect(view.node.scrollTop).toBe(top);
          // An immediate correction may both stop smooth scrolling and set scrollTop.
          expect(view.writes.every((value) => value === top)).toBe(true);
        }
        view.settle();
        expect(view.node.scrollTop).toBe(top);
        view.select("b");
        view.settle();
        view.select("a");
        view.settle();
        expect(view.node.scrollTop).toBe(top);
        expect(view.liveTailPinned).toBe(false);
      },
    );

    it.each([
      { scale: 1.25, viewport: 195.6, limit: 673.6, endGap: 0.7875 },
      { scale: 1.5, viewport: 197.052, limit: 674, endGap: 0.59375 },
    ])("keeps a physical clamp when the rendered end extends past the viewport at $scale scale",
      ({ scale, viewport, limit, endGap }) => {
        const view = returnToDetachedConversation(ordinary);
        vi.stubGlobal("devicePixelRatio", scale);
        view.resizeViewport(viewport);
        // Model the gap between the unsnapped content end (including
        // padding) and the native scroll limit observed in Chrome.
        view.node.style.paddingBottom = `${endGap}px`;
        view.resize(viewport + limit, true);
        expect(view.saved.anchor?.viewportOffsetPx).toBe(-680);
        view.resize(1_000, false);
        expect(view.node.scrollTop).toBe(680);
        expect(view.liveTailPinned).toBe(false);
      },
    );

    it("returns from below to a reachable point past the rounded maximum", () => {
      const view = renderSwitchingConversation(ordinary);
      fireEvent.wheel(view.node, { deltaY: -126 });
      fireEvent.scroll(view.node);
      expect(view.node.scrollTop).toBe(674);
      view.resize(874, true);
      expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -674 });
      view.select("b");
      view.settle();
      fireEvent.wheel(view.node, { deltaY: -980 });
      fireEvent.scroll(view.node);
      expect(view.node.scrollTop).toBe(20);
      const height = vi.spyOn(view.node, "scrollHeight", "get").mockReturnValue(873);
      view.writes.length = 0;
      view.select("a");
      view.settle();
      expect.soft(view.node.scrollTop).toBe(674);
      expect.soft(view.writes.filter((top) => top !== 674)).toEqual([]);
      height.mockRestore();
      view.resize(1_000, false);
      expect(view.node.scrollTop).toBe(674);
      expect(view.liveTailPinned).toBe(false);
    });

    it("keeps a real move to the rounded maximum after a higher physical clamp", () => {
      const view = returnToDetachedConversation(ordinary);
      const height = vi.spyOn(view.node, "scrollHeight", "get").mockReturnValue(873);
      view.resize(874, true);
      expect(view.node.scrollTop).toBe(674);
      view.node.scrollTop = 673;
      fireEvent.scroll(view.node);
      height.mockRestore();
      view.resize(1_000, false);
      expect(view.node.scrollTop).toBe(673);
      expect(view.liveTailPinned).toBe(false);
    });

    it.each([
      { viewport: 200, limit: 674.25, reported: 675 },
      { viewport: 200.375, limit: 674, reported: 675 },
      { viewport: 200.375, limit: 679, reported: 680 },
      { viewport: 200.625, limit: 674, reported: 673 },
    ].flatMap((geometry) => [true, false].map((nativeFirst) => ({ ...geometry, nativeFirst }))))(
      "retains a clamp to $limit with rounded maximum $reported (native first=$nativeFirst)",
      ({ viewport, limit, reported, nativeFirst }) => {
        const view = returnToDetachedConversation(ordinary);
        // A snapped scroll limit can differ from the independently rounded
        // heights by a full CSS pixel at fractional display scales.
        view.resizeViewport(viewport);
        const client = vi.spyOn(view.node, "clientHeight", "get").mockReturnValue(Math.round(viewport));
        const height = vi.spyOn(view.node, "scrollHeight", "get").mockReturnValue(reported + Math.round(viewport));
        view.resize(viewport + limit, nativeFirst);
        expect(view.node.scrollTop).toBe(limit);
        expect(view.saved.anchor?.viewportOffsetPx).toBe(-680);
        client.mockRestore();
        height.mockRestore();
        view.resize(1_000, false);
        expect(view.node.scrollTop).toBe(680);
        expect(view.liveTailPinned).toBe(false);
      },
    );
  });

  it("tracks compensating card resizes after replacing the short history window", async () => {
    const view = returnToDetachedConversation(true);
    view.prependToA(100);
    view.node.scrollTop = 780;
    fireEvent.scroll(view.node);
    await view.replaceHistoryWindow();
    const slot = view.node.querySelector('[data-message-id="message-a"]')!;
    expect(slot.getBoundingClientRect().top).toBe(-680);
    view.resizeEarlierSlot(140, 0);
    expect(slot.getBoundingClientRect().top).toBe(-680);
    view.settle();
    expect(slot.getBoundingClientRect().top).toBe(-680);
    expect(view.liveTailPinned).toBe(false);
  });

  it("keeps a newer ordinary jump if a small slot refinement beats scroll delivery", () => {
    const view = returnToDetachedConversation(true);
    view.node.scrollTop = 240;
    view.writes.length = 0;
    view.resize(1_001, false);
    expect(view.writes).toEqual([]);
    expect(view.node.scrollTop).toBe(240);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -240 });
  });

  it.each(["marker", "search"])("keeps the virtualized %s jump on equal-height measurements", (source) => {
    const view = returnToDetachedConversation();
    if (source === "marker") view.jumpToMessage();
    else act(() => {
      view.node.scrollTop = 240;
      notifyMessageStackScrollWrite(view.node);
    });
    fireEvent.scroll(view.node);
    expect(view.node.scrollTop).toBe(240);
    view.writes.length = 0;
    act(() => {
      view.notifyMeasurement();
      view.settle(false);
    });
    expect(view.writes).toEqual([]);
    expect(view.node.scrollTop).toBe(240);
  });

  it("does not apply the wheel delta twice when a slot measures before native movement", () => {
    const view = returnToDetachedConversation();
    view.node.addEventListener("wheel", () => {
      view.notifyMeasurement();
      view.settle(false);
    }, { once: true });
    fireEvent.wheel(view.node, { deltaY: -80 });
    fireEvent.scroll(view.node);
    expect(view.node.scrollTop).toBe(600);
  });

  it.each([
    { ordinary: true, first: "scroll" }, { ordinary: false, first: "scroll" },
    { ordinary: true, first: "tab" }, { ordinary: false, first: "tab" },
    { ordinary: true, first: "measurement" }, { ordinary: false, first: "measurement" },
  ])("keeps a newer jump to the bottom when $first arrives first (ordinary=$ordinary)", ({ ordinary, first }) => {
    const { view, finish } = returnToLoadingImage(ordinary, 90);
    expect(view.node.scrollTop).toBe(100);
    view.node.scrollTop = 190;
    if (first === "scroll") fireEvent.scroll(view.node);
    if (first === "tab") {
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
    }
    finish();
    expect(view.node.scrollTop).toBe(190);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -190 });
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([
    { top: 99, deliverScroll: true },
    { top: 99.25, deliverScroll: false },
    { top: 100.75, deliverScroll: true },
    { top: 40, deliverScroll: false },
    { top: 420, deliverScroll: false },
    { top: 420, deliverScroll: false, count: 8 },
    { top: 420, deliverScroll: false, shrink: true },
    { top: 420, deliverScroll: false, shrink: true, scrollFirst: true },
  ])("keeps a move to $top before history prepends and a pending image finishes (case %#)", ({
    top, deliverScroll, count, shrink, scrollFirst,
  }) => {
    const { view, finish } = returnToLoadingImage(false, shrink ? 400 : 1_000);
    expect(view.node.scrollTop).toBe(100);
    view.node.scrollTop = top;
    if (scrollFirst) fireEvent.scroll(view.node);
    if (shrink) view.stageHeightOfA(600);
    view.writes.length = 0;
    view.prependToA(80, deliverScroll, count);
    const landing = top + 80 - (shrink ? 100 : 0);
    expect.soft(view.node.scrollTop).toBe(landing);
    expect.soft(view.writes.filter((value) => value !== landing)).toEqual([]);
    // A reader who crossed the loading card's end now owns the next message.
    const afterLoad = top + 80 + (top >= 300 ? 700 : 0);
    finish(1_080);
    expect.soft(view.node.scrollTop).toBe(afterLoad);
    if (shrink) expect.soft(view.saved.anchor).toEqual({ messageId: "incoming", viewportOffsetPx: -120 });
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(afterLoad);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each(["clamp", "measurement"])("uses measured history after a move during a %s retry", (source) => {
    const view = returnToDetachedConversation();
    const article = view.node.querySelector("article")!;
    if (source === "clamp") {
      // The list is already handling native scrolls within this mounted range.
      view.node.scrollTop = 690;
      fireEvent.scroll(view.node);
      view.resizeBeforeMeasurement(875);
      fireEvent.scroll(view.node);
      expect(view.node.scrollTop).toBe(675);
    } else {
      // The card began loading again without a page height change.
      article.setAttribute("data-deferred-content-pending", "true");
      view.notifyMeasurement();
      expect(view.node.scrollTop).toBe(680);
    }
    const top = view.node.scrollTop - 1;
    view.node.scrollTop = top;
    view.writes.length = 0;
    view.prependToA(80, false);
    expect.soft(view.node.scrollTop).toBe(top + 80);
    expect.soft(view.writes.filter((value) => value !== top + 80)).toEqual([]);
    view.node.querySelector("article[data-deferred-content-pending]")?.removeAttribute("data-deferred-content-pending");
    view.resize(1_080, false);
    expect.soft(view.node.scrollTop).toBe(top + 80);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(top + 80);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([
    { loading: true },
    { loading: false },
    { loading: false, move: 1_050, messageId: "message-a", depth: 1_050 },
    { loading: false, move: 1_300, messageId: "incoming", depth: 200 },
    { loading: false, move: 1_300, messageId: "incoming", depth: 200, measure: false },
  ])("keeps an undelivered move across a prepend and immediate switch (loading=$loading, move=$move, measure=$measure)", ({
    loading, move, messageId, depth, measure,
  }) => {
    const { view, finish } = returnToLoadingImage(false, 1_000);
    if (!loading) finish();
    if (move !== undefined) view.resizeBoundary(900, measure);
    const top = move ?? view.node.scrollTop - 1;
    view.node.scrollTop = top;
    view.prependToA(80, false);
    expect.soft(view.node.scrollTop).toBe(top + 80);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    if (loading) finish(1_080);
    if (depth !== undefined) expect.soft(view.saved.anchor).toEqual({ messageId, viewportOffsetPx: -depth });
    expect(view.node.scrollTop).toBe(top + 80);
    expect(view.liveTailPinned).toBe(false);
  });

  it("keeps a move back to the provisional top before the final scroll is delivered", () => {
    const { view, finishWithoutResize } = returnToLoadingImage(false, 1_000);
    view.resize(1_680.125, false);
    const provisional = view.node.scrollTop;
    expect(provisional).toBe(480.125);
    finishWithoutResize("load");
    expect(view.node.scrollTop).toBe(680);
    view.node.scrollTop = provisional;
    fireEvent.scroll(view.node);
    view.prependToA(80);
    expect(view.node.scrollTop).toBe(provisional + 80);
    expect(view.saved.anchor?.viewportOffsetPx).toBe(-provisional);
  });

  it.each([680, 679])("prepends at %s before the final image correction delivers scroll", (top) => {
    const { view, finishWithoutResize } = returnToLoadingImage(false, 1_000);
    view.resize(1_680.125, false);
    expect(view.node.scrollTop).toBe(480.125);
    finishWithoutResize("load");
    expect(view.node.scrollTop).toBe(680);
    if (top !== 680) view.node.scrollTop = top;
    view.writes.length = 0;
    view.prependToA(80, false);
    expect.soft(view.writes.filter((value) => value !== top + 80)).toEqual([]);
    expect.soft(view.node.scrollTop).toBe(top + 80);
    view.settle();
    expect.soft(view.node.scrollTop).toBe(top + 80);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(top + 80);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([false, true])("handles offsetting slot resizes before paint during image load (moved=%s)", (moved) => {
    const { view, finishWithoutResize } = returnToLoadingImage(false, 1_000);
    view.resize(1_900, false);
    view.prependToA(80);
    const slot = view.node.querySelector('[data-message-id="message-a"]')!;
    expect(slot.getBoundingClientRect().top).toBe(-680);
    if (moved) view.node.scrollTop = 720;
    view.writes.length = 0;
    const target = moved ? 720 : 800;
    act(() => {
      // Read within the observer delivery, before React commits its retry.
      view.resizeEarlierSlot(120, 0);
      expect.soft(slot.getBoundingClientRect().top).toBe(120 - target);
      expect.soft(view.node.scrollTop).toBe(target);
    });
    view.settle();
    finishWithoutResize("load");
    expect(view.writes.filter((value) => value !== target)).toEqual([]);
    expect(view.node.scrollTop).toBe(target);
    expect(view.liveTailPinned).toBe(false);
  });

  it("keeps the loading card visible throughout a history prepend", () => {
    const { view, finish } = returnToLoadingImage(false, 1_000);
    view.writes.length = 0;
    view.prependToA(80);
    expect.soft(view.writes.filter((top) => top > 180)).toEqual([]);
    expect(view.node.scrollTop).toBe(180);
    finish(1_080);
    expect(view.node.scrollTop).toBe(760);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([
    { event: "error", growth: 40 },
    { event: "load", growth: 0 },
  ] as const)("keeps the visible point through earlier growth after image $event without a scroll", ({ event, growth }) => {
    const { view, finishWithoutResize } = returnToLoadingImage(false, 1_000);
    view.prependToA(80);
    const slot = view.node.querySelector('[data-message-id="message-a"]')!;
    expect(slot.getBoundingClientRect().top).toBe(-100);
    finishWithoutResize(event);
    expect(view.node.scrollTop).toBe(180);
    // No scroll follows a landing that already shows the shorter card.
    view.resizeEarlierSlot(120, growth);
    expect.soft(slot.getBoundingClientRect().top).toBe(-100);
    view.settle(false);
    expect(slot.getBoundingClientRect().top).toBe(-100);
    expect(view.liveTailPinned).toBe(false);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(220);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([true, false])("keeps tail follow while an earlier image loads after switching (ordinary=%s)", (ordinary) => {
    const { view, finish } = returnToLoadingImage(ordinary, 1_000, true);
    expect(view.node.scrollTop).toBe(1_100);
    finish();
    expect(view.node.scrollTop).toBe(1_800);
    expect(view.liveTailPinned).toBe(true);
  });

  it.each([true, false])("respects new input while an image is still loading (ordinary=%s)", (ordinary) => {
    const { view, finish } = returnToLoadingImage(ordinary, 1_000);
    fireEvent.wheel(view.node, { deltaY: -30 });
    fireEvent.scroll(view.node);
    expect(view.node.scrollTop).toBe(70);
    finish();
    expect(view.node.scrollTop).toBe(70);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([true, false])("drops a removed reading point when A remounts with a collapsed card (ordinary=%s)", (ordinary) => {
    const view = renderSwitchingConversation(ordinary);
    fireEvent.wheel(view.node, { deltaY: -120 });
    fireEvent.scroll(view.node);
    view.select("b");
    view.settle();
    view.stageHeightOfA(300);
    fireEvent.wheel(view.node, { deltaY: -980 });
    fireEvent.scroll(view.node);
    expect(view.node.scrollTop).toBe(20);
    view.select("a");
    view.settle(false);
    expect(view.node.scrollTop).toBe(100);
    view.appendToA();
    expect(view.node.scrollTop).toBe(100);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([true, false])("does not chase output once a placeholder resolves to a short card (ordinary=%s)", (ordinary) => {
    const view = returnToDetachedConversation(ordinary);
    const card = view.node.querySelector("article")!;
    card.setAttribute("data-deferred-content-pending", "true");
    view.resize(300, true);
    card.removeAttribute("data-deferred-content-pending");
    view.appendToA();
    expect(view.node.scrollTop).toBe(100);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([
    { ordinary: true, pending: false },
    { ordinary: false, pending: false },
    { ordinary: true, pending: true },
    { ordinary: false, pending: true },
  ])("keeps a collapsed card in view on append (ordinary=$ordinary, pending=$pending)", ({ ordinary, pending }) => {
    const view = returnToDetachedConversation(ordinary);
    if (pending) {
      view.resize(875, true);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
    }
    const card = view.node.querySelector("article")!;
    fireEvent.mouseDown(card);
    fireEvent.click(card);
    view.resize(300, true);
    expect(view.node.scrollTop).toBe(100);
    view.appendToA();
    expect(view.node.scrollTop).toBe(100);
    expect(view.liveTailPinned).toBe(false);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(100);
  });

  it.each([
    { ordinary: true, switchImmediately: false, appendFirst: true },
    { ordinary: false, switchImmediately: false, appendFirst: true },
    { ordinary: true, switchImmediately: false },
    { ordinary: false, switchImmediately: false },
    { ordinary: true, switchImmediately: true },
    { ordinary: false, switchImmediately: true },
    { ordinary: true, switchImmediately: false, native: true },
    { ordinary: false, switchImmediately: true, native: true },
  ])("stays put after partial collapse (ordinary=$ordinary, switch=$switchImmediately, appendFirst=$appendFirst, native=$native)", ({
    ordinary, switchImmediately, appendFirst, native,
  }) => {
    const view = renderSwitchingConversation(ordinary,
      native ? <details open><summary>Failure</summary><pre>Excerpt</pre></details> :
      <button aria-expanded="true" onClick={(event) => {
        event.currentTarget.setAttribute("aria-expanded", "false");
        view.resizeBeforeMeasurement(750);
      }}>Collapse</button>,
    );
    fireEvent.wheel(view.node, { deltaY: -120 });
    fireEvent.scroll(view.node);
    const toggle = view.node.querySelector(native ? "summary" : "button")!;
    fireEvent.mouseDown(toggle);
    fireEvent.mouseUp(toggle);
    fireEvent.click(toggle);
    if (native) {
      expect(toggle.closest("details")).not.toHaveAttribute("open");
      view.resizeBeforeMeasurement(750);
    }
    expect(view.node.scrollTop).toBe(550);
    view.writes.length = 0;
    if (switchImmediately) view.select("b");
    else if (!appendFirst) view.resize(750, true);
    view.appendToA(appendFirst ? 300 : 90);
    if (appendFirst) expect(view.writes.filter((top) => top > 550)).toEqual([]);
    if (switchImmediately) {
      view.select("a");
      view.settle();
    }
    expect(view.node.scrollTop).toBe(550);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([
    { ordinary: true, queued: false, bottom: true },
    { ordinary: false, queued: false, bottom: true },
    { ordinary: true, queued: true, bottom: false },
    { ordinary: false, queued: true, bottom: true },
  ])("holds the preceding message after Hide (ordinary=$ordinary, queued=$queued, bottom=$bottom)", ({ ordinary, queued, bottom }) => {
    const storageKey = `hide-${ordinary}-${queued}`;
    const content = ordinary
      ? <LongPeerMessage storageKey={storageKey} text={"Report\n" + "details ".repeat(90)} />
      : <DelegationFanInMessage storageKey={storageKey} text={"Report\nResults"} />;
    const view = renderSwitchingConversation(ordinary, undefined, { queued, content });
    view.resizeViewport(600);
    fireEvent.click(view.node.querySelector("button")!);
    view.resize(1_350, false);
    view.end();
    view.settle();
    fireEvent.wheel(view.node, { deltaY: -10 });
    fireEvent.scroll(view.node);
    expect(view.node.scrollTop).toBe(740);
    expect(view.saved.anchor?.messageId).toBe("message-a");
    const controls = view.node.querySelectorAll("button");
    expect(controls).toHaveLength(2);
    fireEvent.click(controls[bottom ? 1 : 0]!);
    expect(view.node.querySelectorAll("button")).toHaveLength(1);
    view.resizeBeforeMeasurement(1_100);
    expect(view.node.scrollTop).toBe(500);
    if (queued) view.resize(1_100, true);
    view.select("b");
    view.settle();
    view.appendToA();
    view.select("a");
    view.settle();
    expect(view.node.querySelector("button")).toHaveAttribute("aria-expanded", "false");
    expect(view.node.scrollTop).toBe(500);
    expect(view.liveTailPinned).toBe(false);
  });

  it("keeps a measured clamp through another switch before native scroll", () => {
    const view = returnToDetachedConversation();
    view.resizeViewport(325, false);
    view.resizeBeforeMeasurement(1_003);
    expect(view.node.scrollTop).toBe(675);
    view.select("b");
    view.resizeViewport(200);
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(680);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([
    { input: "pointer", clamp: "activation" },
    { input: "touch", clamp: "activation" },
    { input: "pointer", clamp: "native" },
    { input: "touch", clamp: "native" },
    { input: "pointer", clamp: "measurement" },
    { input: "touch", clamp: "measurement" },
  ])("reattaches on an owned $input bottom landing after $clamp clamp", ({ input, clamp }) => {
    const view = renderSwitchingConversation();
    fireEvent.wheel(view.node, { deltaY: -120 });
    fireEvent.scroll(view.node);
    view.select("b");
    view.settle();
    if (clamp === "activation") {
      view.resizeViewport(325);
      fireEvent.wheel(view.node, { deltaY: -200 });
      fireEvent.scroll(view.node);
      expect(view.node.scrollTop).toBe(675);
    }
    view.select("a");
    if (clamp !== "activation") {
      view.settle();
      if (clamp === "native") view.resize(875, true);
      else view.resizeViewport(325, false);
    }
    expect(view.node.scrollTop).toBe(675);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -680 });

    // Layout exposes three pixels of travel before its measurement callback.
    // The reader takes that travel to the new bottom while the old anchor is
    // still unreachable. Explicit input must win over passive restoration.
    view.resizeBeforeMeasurement(clamp === "native" ? 878 : 1_003);
    expect(view.node.scrollTop).toBe(675);
    if (input === "pointer") fireEvent.mouseDown(view.node, { button: 0 });
    else {
      fireEvent.touchStart(view.node, { touches: [{ clientY: 100 }] });
      fireEvent.touchMove(view.node, { touches: [{ clientY: 97 }] });
    }
    view.node.scrollTop = 678;
    fireEvent.scroll(view.node);
    if (input === "pointer") fireEvent.mouseUp(view.node, { button: 0 });
    else fireEvent.touchEnd(view.node, { touches: [] });
    expect.soft(view.saved.shouldStick).toBe(true);
    expect.soft(view.liveTailPinned).toBe(true);
    expect(view.node.scrollTop).toBe(678);
    view.appendToA();
    expect(view.node.scrollTop).toBe(768);
  });

  it.each([
    { ordinary: false, owned: true },
    { ordinary: true, owned: true },
    { ordinary: true, owned: false },
  ])("checks ownership at the bottom when measurement beats scroll (ordinary=$ordinary, owned=$owned)", ({ ordinary, owned }) => {
    const view = returnToDetachedConversation(ordinary);
    if (owned) fireEvent.mouseDown(view.node, { button: 0 });
    view.node.scrollTop = 800;
    view.notifyMeasurement();
    fireEvent.scroll(view.node);
    if (owned) fireEvent.mouseUp(view.node, { button: 0 });
    expect(view.liveTailPinned).toBe(owned);
    view.appendToA();
    expect(view.node.scrollTop).toBe(owned ? 890 : 800);
  });

  it.each([false, true])("requests unloaded history at the released track position (scroll first=%s)", async (scrollFirst) => {
    const view = returnToDetachedConversation(false, undefined, { withHistory: true });
    view.setHistoryStart(3);
    view.settle();
    const demands: SessionHistoryPageDemand[] = [];
    const remove = addSessionHistoryPageDemandListener((demand) => demands.push(demand));
    try {
      Object.defineProperty(view.node, "offsetWidth", { value: view.node.clientWidth + 16 });
      fireEvent.mouseDown(view.node, { button: 0, clientX: 1_008, clientY: 18 });
      expect(view.node.scrollTop).toBe(0);
      if (scrollFirst) fireEvent.scroll(view.node);
      fireEvent.mouseUp(document, { button: 0 });
      if (!scrollFirst) fireEvent.scroll(view.node);
      await act(async () => { await vi.runOnlyPendingTimersAsync(); });
      expect(demands).toMatchObject([{ sessionId: "a", direction: "around", position: 0 }]);
    } finally {
      remove();
    }
  });

  it.each([
    { initialRows: 28, update: "message" },
    { initialRows: 30, update: "message" },
    { initialRows: 28, update: "first prompt" },
    { initialRows: 30, update: "second prompt" },
  ].flatMap(test => [0, 3].map(gap => ({ ...test, gap }))))(
    "recognizes a drag ending $gap px above the old tail before appending a $update ($initialRows rows)",
    ({ initialRows, update, gap }) => {
      const view = renderSwitchingConversation("auto", undefined, undefined, { initialRows });
      if (update === "second prompt") view.appendPromptToA();
      fireEvent.wheel(view.node, { deltaY: -300 });
      fireEvent.scroll(view.node);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      const limit = view.node.scrollHeight - view.node.clientHeight;
      expect(view.node.scrollTop).toBe(limit - 300);
      const row = view.node.querySelector(`[data-message-id="later-${initialRows - 6}"] article`)!;
      fireEvent.mouseDown(row, { button: 0 });
      view.node.scrollTop = limit - gap;
      if (update === "message") view.appendToA(300, undefined, false);
      else view.appendPromptToA();
      fireEvent.mouseUp(document);
      fireEvent.scroll(view.node);
      const expected = gap ? limit - gap : limit + (update === "message" ? 300 : 100);
      expect.soft(view.node.scrollTop).toBe(expected);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(expected);
      expect(view.liveTailPinned).toBe(!gap);
    },
  );

  it.each([
    { measured: 3_600, viewport: 300, move: null, follow: false },
    { measured: 3_700, viewport: 100, move: null, follow: true },
    { measured: 3_600, viewport: 250, move: 3_650, follow: true },
    { measured: 3_700, viewport: 100, move: 3_697, follow: false },
  ])("resolves a measured drag at $measured before append (viewport=$viewport, move=$move)", ({
    measured, viewport, move, follow,
  }) => {
    const view = renderSwitchingConversation("auto", undefined, undefined, { initialRows: 30 });
    fireEvent.wheel(view.node, { deltaY: -300 });
    fireEvent.scroll(view.node);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(3_400);
    fireEvent.mouseDown(view.node.querySelector('[data-message-id="later-24"] article')!, { button: 0 });
    view.node.scrollTop = measured;
    view.notifyMeasurement();
    view.resizeViewport(viewport, false);
    expect(view.node.scrollTop).toBe(measured);
    if (move !== null) view.node.scrollTop = move;
    view.writes.length = 0;
    view.appendToA(300, undefined, false);
    fireEvent.mouseUp(document);
    fireEvent.scroll(view.node);
    const newEnd = view.node.scrollHeight - viewport;
    if (!follow) expect.soft(view.writes).not.toContain(newEnd);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(follow ? newEnd : move ?? measured);
    expect(view.liveTailPinned).toBe(follow);
  });

  it.each([28, 30].flatMap(initialRows => [
    { initialRows, gap: 100, scrollFirst: false },
    { initialRows, gap: 100, scrollFirst: true },
    { initialRows, gap: 50, scrollFirst: true },
    { initialRows, gap: 0, scrollFirst: false },
  ]))("preserves a drag $gap px short of the end through queue removal ($initialRows rows, scroll first=$scrollFirst)",
    ({ initialRows, gap, scrollFirst }) => {
      const view = renderSwitchingConversation("auto", undefined, undefined, { initialRows, withHistory: true });
      view.appendPromptToA();
      fireEvent.wheel(view.node, { deltaY: -300 });
      fireEvent.scroll(view.node);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      const limit = view.node.scrollHeight - view.node.clientHeight;
      expect(view.node.scrollTop).toBe(limit - 300);
      fireEvent.mouseDown(view.node.querySelector(`[data-message-id="later-${initialRows - 6}"] article`)!, { button: 0 });
      view.node.scrollTop = limit - gap;
      view.removeLastPromptFromA();
      if (scrollFirst) fireEvent.scroll(view.node);
      fireEvent.mouseUp(document);
      if (!scrollFirst) fireEvent.scroll(view.node);
      expect.soft(view.liveTailPinned).toBe(gap === 0);
      view.appendToA(300);
      const expected = gap ? limit - gap : limit + 200;
      expect.soft(view.node.scrollTop).toBe(expected);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(expected);
      expect(view.liveTailPinned).toBe(gap === 0);
    },
  );

  it.each([28, 30].flatMap(initialRows => [
    { initialRows, action: "hold" },
    { initialRows, action: "release" },
    { initialRows, action: "move" },
    { initialRows, action: "before measurement" },
  ]))("retains a delivered drag through queue shrink and regrowth before clamp scroll ($initialRows rows, $action)",
    ({ initialRows, action }) => {
      const view = renderSwitchingConversation("auto", undefined, undefined, { initialRows, withHistory: true });
      view.appendPromptToA();
      fireEvent.wheel(view.node, { deltaY: -300 });
      fireEvent.scroll(view.node);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      const end = view.node.scrollHeight - view.node.clientHeight;
      fireEvent.mouseDown(view.node.querySelector(`[data-message-id="later-${initialRows - 6}"] article`)!, { button: 0 });
      view.node.scrollTop = end - 50;
      fireEvent.scroll(view.node);
      if (action === "release") fireEvent.mouseUp(document);
      if (action === "before measurement") view.resizeBeforeMeasurement(view.node.scrollHeight - 100);
      else view.removeLastPromptFromA();
      expect(view.node.scrollTop).toBe(end - 100);
      if (action === "move") view.node.scrollTop = end - 130;
      view.appendToA(300);
      if (action !== "release") fireEvent.mouseUp(document);
      const expected = end - (action === "move" ? 130 : 50);
      expect.soft(view.node.scrollTop).toBe(expected);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(expected);
      expect(view.liveTailPinned).toBe(false);
    },
  );

  it.each([26, 30])("keeps a surviving prompt in place across an equal-height queue update (%i rows)", initialRows => {
    const view = renderSwitchingConversation("auto", undefined, undefined, { initialRows });
    for (let i = 0; i < 4; i++) view.appendPromptToA();
    fireEvent.wheel(view.node, { deltaY: -80 });
    fireEvent.scroll(view.node);
    const top = () => view.node.querySelector('[data-session-search-item-key="pendingPrompt:queue-1"]')!
      .getBoundingClientRect().top;
    expect(top()).toBe(-20);
    view.replaceQueueHeadFromA();
    expect.soft(top()).toBe(-20);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(top()).toBe(-20);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each(["arrow", "End before prepend", "End before frame"])(
    "honors the latest command when an older prompt appears before request completion (%s)",
    async command => {
      const end = command !== "arrow";
      const view = renderSwitchingConversation("history", undefined, undefined, { withHistory: true });
      view.setHistoryStart(2);
      view.settle();
      fireEvent.wheel(view.node, { deltaY: -300 });
      fireEvent.scroll(view.node);
      let finish!: (applied: boolean) => void;
      const request = vi.fn(() => new Promise<boolean>(resolve => { finish = resolve; }));
      // Let the history hook release its prefix hold before adopting the page.
      act(() => vi.advanceTimersByTime(500));
      view.settle();
      const prefix = view.historyPrefix;
      view.previousPrompt(request);
      expect(request).toHaveBeenCalledOnce();
      if (command === "End before prepend") {
        view.end();
        view.settle();
        expect(view.liveTailPinned).toBe(true);
      }
      // A short first row centers below the top of the viewport.
      view.prependToA(120, true, 1, command === "End before frame" ? view.end : undefined);
      expect(view.historyPrefix).not.toBe(prefix);
      const top = () => view.node.querySelector('[data-message-id="older"]')!.getBoundingClientRect().top;
      const limit = () => view.node.scrollHeight - view.node.clientHeight;
      expect.soft(view.liveTailPinned).toBe(end);
      if (end) expect.soft(view.node.scrollTop).toBe(limit());
      else expect(top()).toBeCloseTo(40);
      await act(async () => finish(true));
      view.appendToA(300);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.liveTailPinned).toBe(end);
      if (end) expect(view.node.scrollTop).toBe(limit());
      else expect(top()).toBeCloseTo(40);
    },
  );

  it("lets a newer off-window marker supersede a queued jump to latest", async () => {
    const view = returnToDetachedConversation();
    const demands: SessionHistoryPageDemand[] = [];
    const remove = addSessionHistoryPageDemandListener(demand => demands.push(demand));
    try {
      view.requestHistoryBoundary("bottom");
      view.setHasNewerHistory(false);
      await act(async () => completeSessionHistoryPageDemand(demands[0]!.requestId, true));
      const { unmount } = view.jumpToMarker("older", true);
      expect(demands[1]?.direction).toBe("around");
      view.prependToA(200);
      await act(async () => completeSessionHistoryPageDemand(demands[1]!.requestId, true));
      view.settle();
      unmount();
      expect(view.node.scrollTop).toBe(0);
      expect(view.liveTailPinned).toBe(false);
    } finally {
      remove();
    }
  });

  it.each(["latest", "released drag", "held drag", "click"])(
    "respects newer input before a loaded marker can jump (%s)", async (action) => {
      const view = returnToDetachedConversation();
      view.setHasNewerHistory(true);
      const demands: SessionHistoryPageDemand[] = [];
      const remove = addSessionHistoryPageDemandListener(demand => demands.push(demand));
      try {
        const { unmount } = view.jumpToMarker("older", true);
        expect(demands[0]?.direction).toBe("around");
        view.prependToA(200);
        await act(async () => completeSessionHistoryPageDemand(demands[0]!.requestId, true));
        const latest = action === "latest";
        if (latest) {
          view.requestHistoryBoundary("bottom");
          expect(demands[1]?.direction).toBe("tail");
        } else {
          fireEvent.mouseDown(view.node.querySelector('[data-message-id="message-a"] article')!, { button: 0 });
          if (action !== "click") view.node.scrollTop = 600;
          if (action !== "held drag") fireEvent.mouseUp(document, { button: 0 });
        }
        view.nextFrame();
        if (action === "held drag") fireEvent.mouseUp(document, { button: 0 });
        if (latest) {
          view.setHasNewerHistory(false);
          await act(async () => completeSessionHistoryPageDemand(demands[1]!.requestId, true));
        }
        view.settle();
        unmount();
        const expected = latest ? 1_000 : action === "click" ? 0 : 600;
        expect.soft(view.node.scrollTop).toBe(expected);
        view.select("b");
        view.settle();
        view.appendToA(90);
        view.select("a");
        view.settle();
        expect(view.node.scrollTop).toBe(latest ? 1_090 : expected);
        expect(view.liveTailPinned).toBe(latest);
      } finally {
        remove();
      }
    },
  );

  it.each([
    { source: "marker", input: "none" }, { source: "fallback", input: "none" },
    { source: "marker", input: "wheel" }, { source: "fallback", input: "wheel" },
    { source: "fallback", input: "drag before resize" },
    { source: "overview", input: "none" }, { source: "board", input: "none" },
    { source: "overview", input: "drag before resize" }, { source: "board", input: "drag before resize" },
  ])("keeps a loading jump through queue reflow unless the reader moves ($source, input=$input)",
    async ({ source, input }) => {
      const view = renderSwitchingConversation("history", undefined,
        { queued: true, content: "Pending prompt" }, { withHistory: true });
      const page = () => view.node.querySelector(".session-conversation-page")!;
      const prompt = () => view.node.querySelector(".conversation-queued-tail .message-slot")!;
      view.resizeBeforeMeasurement(3_500);
      view.notifyMeasurement(page());
      view.settle();
      fireEvent.wheel(view.node, { deltaY: -300 });
      view.node.scrollTop = view.historyPrefix + 3_000;
      fireEvent.scroll(view.node);
      expect(prompt().getBoundingClientRect().top).toBeCloseTo(-100);
      view.select("b");
      view.settle();
      view.select("a");
      view.notifyMeasurement(page());
      view.settle();
      expect(prompt().getBoundingClientRect().top).toBeCloseTo(-100);
      const demands: SessionHistoryPageDemand[] = [];
      const remove = addSessionHistoryPageDemandListener(demand => demands.push(demand));
      const requestOlder = vi.fn(() => true);
      try {
        const fallback = source === "fallback";
        const marker = source === "board" ? view.jumpFromBoard("older")
          : source === "overview" ? null : view.jumpToMarker("older", true, requestOlder);
        if (source === "overview") view.jumpFromOverview(0);
        expect(demands[0]?.direction).toBe("around");
        const complete = (applied: boolean) =>
          act(async () => completeSessionHistoryPageDemand(demands[0]!.requestId, applied));
        if (fallback) await complete(false);
        expect(requestOlder).toHaveBeenCalledTimes(fallback ? 1 : 0);
        view.appendToA(300);
        expect(prompt().getBoundingClientRect().top).toBeCloseTo(-100);
        if (input === "wheel") {
          fireEvent.wheel(view.node, { deltaY: -60 });
          fireEvent.scroll(view.node);
        } else if (input === "drag before resize") {
          fireEvent.mouseDown(prompt(), { button: 0 });
          view.node.scrollTop -= 60;
          view.resizeViewport(199, false);
          fireEvent.mouseUp(document);
        }
        view.publishLastPage(200);
        marker?.rerender();
        view.notifyMeasurement(page());
        if (!fallback) await complete(true);
        view.settle();
        marker?.unmount();
        const moved = input !== "none";
        const chosenTop = () => (moved ? prompt() : view.node.querySelector('[data-message-id="older"]'))
          ?.getBoundingClientRect().top;
        const expected = moved ? -40 : 0;
        expect.soft(view.node.scrollTop).toBeCloseTo(moved ? 3_440 : 0);
        expect.soft(chosenTop()).toBeCloseTo(expected);
        view.select("b");
        view.settle();
        view.select("a");
        view.settle();
        expect(chosenTop()).toBeCloseTo(expected);
        expect(view.liveTailPinned).toBe(false);
      } finally {
        remove();
      }
    });

  it.each([0, 2])(
    "keeps live follow when an ordinary marker centers at the end after %i px growth",
    (growth) => {
      const view = renderSwitchingConversation("auto", undefined, undefined, { initialRows: 26 });
      view.jumpToMarker("missing");
      expect(view.liveTailPinned).toBe(true);
      view.resizeBeforeMeasurement(view.node.scrollHeight + growth);
      const last = view.node.querySelector<HTMLElement>('[data-message-id="later-23"]')!;
      last.scrollIntoView = vi.fn();
      view.jumpToMarker("later-23");
      expect(last.scrollIntoView).toHaveBeenCalled();
      view.node.scrollTop = view.node.scrollHeight - view.node.clientHeight;
      fireEvent.scroll(view.node);
      view.appendToA(300);
      expect(view.liveTailPinned).toBe(true);
      expect(view.node.scrollTop).toBe(view.node.scrollHeight - view.node.clientHeight);
    },
  );

  it.each([
    { id: "later-26", scrollFirst: false, follow: false },
    { id: "later-26", scrollFirst: true, follow: false },
    { id: "later-27", scrollFirst: true, follow: true },
  ])("uses the final virtualized marker center for $id (scroll first=$scrollFirst)",
    ({ id, scrollFirst, follow }) => {
      const view = renderSwitchingConversation("auto", undefined, undefined, { initialRows: 30 });
      const slot = () => view.node.querySelector<HTMLElement>(`[data-message-id="${id}"]`)!;
      const top = () => slot().getBoundingClientRect().top;
      const center = vi.fn(() => { view.node.scrollTop += top() - 50; });
      slot().querySelector<HTMLElement>(".message-slot")!.scrollIntoView = center;
      view.jumpToMarker(id);
      expect(center).toHaveBeenCalledWith({ block: "center", behavior: "auto" });
      expect(top()).toBe(follow ? 100 : 50);
      if (scrollFirst) fireEvent.scroll(view.node);
      expect.soft(view.liveTailPinned).toBe(follow);
      view.appendToA(300);
      const expectedTop = follow ? view.node.scrollHeight - view.node.clientHeight : 3_650;
      expect.soft(view.node.scrollTop).toBe(expectedTop);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.liveTailPinned).toBe(follow);
      expect(view.node.scrollTop).toBe(expectedTop);
      if (!follow) expect(top()).toBe(50);
    },
  );

  it("keeps a detached last-marker landing stable when native centering is already clamped", () => {
    const view = renderSwitchingConversation("auto", undefined, undefined, { initialRows: 30 });
    view.resizeViewport(1_200);
    view.settle();
    fireEvent.wheel(view.node, { deltaY: -300 });
    fireEvent.scroll(view.node);
    expect(view.liveTailPinned).toBe(false);
    const slot = view.node.querySelector<HTMLElement>('[data-message-id="later-27"] .message-slot')!;
    slot.scrollIntoView = vi.fn(() => {
      expect(view.node.scrollTop).toBe(view.node.scrollHeight - view.node.clientHeight);
      view.node.scrollTop += slot.parentElement!.getBoundingClientRect().top - 550;
    });
    view.jumpToMarker("later-27");
    expect(slot.scrollIntoView).toHaveBeenCalledOnce();
    fireEvent.scroll(view.node);
    const offset = () => view.node.querySelector('[data-message-id="later-16"]')!.getBoundingClientRect().top;
    expect(offset()).toBe(0);
    view.resizeEarlierSlot(140, 40);
    view.settle(false);
    expect.soft(offset()).toBe(0);
    expect(view.liveTailPinned).toBe(false);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(offset()).toBe(0);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each(["following", "detached", "deferred", "interrupted"])(
    "uses the true end when centering the last marker above a short queue (%s)", (mode) => {
      const view = renderSwitchingConversation("auto", undefined,
        { queued: true, content: "Pending prompt" }, { initialRows: 30 });
      // The measured list includes the virtualizer's row gaps. The queue
      // extends past that list but fits below the centered last message.
      view.resizeBeforeMeasurement(4_400);
      view.resizeViewport(1_200);
      view.settle();
      if (mode === "detached") {
        fireEvent.wheel(view.node, { deltaY: -300 });
        fireEvent.scroll(view.node);
      }
      expect(view.liveTailPinned).toBe(mode !== "detached");
      const id = "later-27";
      const slot = view.node.querySelector<HTMLElement>(`[data-message-id="${id}"] .message-slot`)!;
      const center = vi.fn(() => {
        view.node.scrollTop += slot.parentElement!.getBoundingClientRect().top - 550;
      });
      slot.scrollIntoView = center;
      const delayed = mode === "deferred" || mode === "interrupted";
      if (delayed) slot.removeAttribute("data-session-search-item-key");
      const { unmount } = view.jumpToMarker(id, true);
      const limit = () => view.node.scrollHeight - view.node.clientHeight;
      if (delayed) {
        expect(view.node.scrollTop).toBeLessThan(limit() - 72);
        if (mode === "interrupted") fireEvent.wheel(view.node, { deltaY: -150 });
        slot.dataset.sessionSearchItemKey = `message:${id}`;
        view.nextFrame();
      }
      unmount();
      const follow = mode === "following" || mode === "deferred";
      expect(center).toHaveBeenCalledTimes(mode === "interrupted" ? 0 : 1);
      if (mode !== "interrupted") expect(view.node.scrollTop).toBe(limit());
      expect.soft(view.liveTailPinned).toBe(follow);
      const chosenTop = view.node.scrollTop;
      view.select("b");
      view.settle();
      view.appendToA(300);
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(follow ? limit() : chosenTop);
      expect(view.liveTailPinned).toBe(follow);
    },
  );

  it("keeps following after choosing a marker in a conversation that fits", () => {
    const view = renderSwitchingConversation("auto", undefined, undefined, { initialRows: 3 });
    view.resizeViewport(view.node.scrollHeight);
    const first = view.node.querySelector<HTMLElement>('[data-message-id="older"]')!;
    first.scrollIntoView = vi.fn();
    view.jumpToMarker("older");
    view.appendToA(300);
    expect(view.node.scrollTop).toBe(300);
    expect(view.liveTailPinned).toBe(true);
  });

  it.each([
    { initialRows: 30, following: true, scrollFirst: false },
    { initialRows: 30, following: false, scrollFirst: false },
    { initialRows: 26, following: false, scrollFirst: false },
    { initialRows: 26, following: true, scrollFirst: false },
    { initialRows: 26, following: true, scrollFirst: true },
  ])("keeps a marker jump through dispatch and return ($initialRows rows, following=$following, scroll first=$scrollFirst)",
    ({ initialRows, following, scrollFirst }) => {
      const view = renderSwitchingConversation("auto", undefined, { queued: true, content: "Pending prompt" }, { initialRows });
      const start = view.node.scrollHeight - 100;
      view.resizeBeforeMeasurement(start + 600);
      view.notifyMeasurement(view.node.querySelector(".session-conversation-page")!);
      view.settle();
      if (!following) {
        fireEvent.wheel(view.node, { deltaY: -300 });
        fireEvent.scroll(view.node);
        expect(view.node.scrollTop).toBe(start + 100);
      }
      const id = `later-${initialRows - 6}`;
      const target = () => view.node.querySelector(`[data-message-id="${id}"]`)!.getBoundingClientRect().top;
      if (initialRows === 26) {
        view.select("b");
        view.settle();
        view.select("a");
        view.settle();
      }
      const slot = view.node.querySelector<HTMLElement>(`[data-message-id="${id}"]`)!;
      const scrollIntoView = vi.fn();
      slot.scrollIntoView = scrollIntoView;
      view.jumpToMarker(id);
      if (initialRows === 26) {
        expect(scrollIntoView).toHaveBeenCalledWith({ block: "center", behavior: "smooth" });
        // The browser starts moving only after the marker click returns.
        expect(view.liveTailPinned).toBe(false);
        view.node.scrollTop += target() - 50;
        if (scrollFirst) fireEvent.scroll(view.node);
      }
      expect(target()).toBe(50);
      view.deliverPromptAfterOutput(300);
      expect.soft(target()).toBe(50);
      view.settle();
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(target()).toBe(50);
      expect(view.liveTailPinned).toBe(false);
    },
  );

  it.each([
    { initialRows: 28, depth: 150 },
    { initialRows: 30, depth: -100 },
  ])("uses the latest drag before dispatch of the queued prompt ($initialRows rows)", ({ initialRows, depth }) => {
    const view = renderSwitchingConversation("auto", undefined, { queued: true, content: "Pending prompt" }, { initialRows });
    const start = view.node.scrollHeight - 100;
    view.resizeBeforeMeasurement(start + 600);
    view.notifyMeasurement(view.node.querySelector(".session-conversation-page")!);
    view.settle();
    fireEvent.wheel(view.node, { deltaY: -300 });
    fireEvent.scroll(view.node);
    expect(view.node.scrollTop).toBe(start + 100);
    fireEvent.mouseDown(view.node.querySelector(".conversation-queued-tail .message-slot")!, { button: 0 });
    view.node.scrollTop = start + depth;
    view.deliverPromptAfterOutput(300);
    fireEvent.mouseUp(document);
    fireEvent.scroll(view.node);
    const expected = start + depth + (depth > 0 ? 300 : 0);
    expect.soft(view.node.scrollTop).toBe(expected);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(expected);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each(["drag", "click", "return to live", "pending correction"])(
    "settles queued input before append with a pending history action (%s)", async (action) => {
      const view = renderSwitchingConversation("auto", undefined, { queued: true, content: "Pending prompt" }, {
        initialRows: 30, withHistory: action === "pending correction",
      });
      const demands: SessionHistoryPageDemand[] = [];
      const remove = addSessionHistoryPageDemandListener(demand => demands.push(demand));
      try {
        const resume = action === "return to live";
        view.resizeBeforeMeasurement(resume ? 3_900 : 4_500);
        if (resume) view.setHasNewerHistory(true);
        view.select("b");
        view.settle();
        view.select("a");
        view.settle();
        if (resume) {
          view.requestHistoryBoundary("bottom");
          view.resizeBeforeMeasurement(4_500);
          view.setHasNewerHistory(false);
          await act(async () => completeSessionHistoryPageDemand(demands[0]!.requestId, true));
          view.settle();
        }
        expect(view.liveTailPinned).toBe(true);
        fireEvent.wheel(view.node, { deltaY: -300 });
        fireEvent.scroll(view.node);
        expect(view.node.scrollTop).toBe(4_000);
        if (action === "drag" || action === "click") view.requestHistoryBoundary("top");
        if (action === "pending correction") {
          view.setHistoryStart(1);
          view.settle(false);
          expect(view.node.scrollTop).toBeGreaterThan(4_000);
          fireEvent.scroll(view.node);
          view.setHistoryStart(0);
          view.settle(false);
          expect(view.node.scrollTop).toBeCloseTo(4_000, 6);
        }
        const prompt = view.node.querySelector(".conversation-queued-tail .message-slot")!;
        fireEvent.mouseDown(prompt, { button: 0 });
        if (action !== "click") view.node.scrollTop = resume ? 4_300 : 4_050;
        view.appendToA(300, undefined, false);
        fireEvent.mouseUp(document);
        fireEvent.scroll(view.node);
        if (action === "drag" || action === "click") {
          await act(async () => completeSessionHistoryPageDemand(demands[0]!.requestId, false));
        }
        view.settle();
        expect.soft(view.liveTailPinned).toBe(resume);
        view.resize(4_900, false);
        view.notifyMeasurement(view.node.querySelector(".session-conversation-page")!);
        view.settle();
        expect(view.node.scrollTop).toBe(resume ? 4_700 : action === "click" ? 0 : 4_350);
      } finally {
        remove();
      }
    },
  );

  it.each([
    { initialRows: 28, end: false }, { initialRows: 28, end: true },
    { initialRows: 29, end: false }, { initialRows: 29, end: true },
    { initialRows: 30, end: false }, { initialRows: 30, end: true },
  ])("keeps a queued drag before scroll when output follows $initialRows rows (end=$end)", ({ initialRows, end }) => {
    const view = renderSwitchingConversation("auto", undefined, { queued: true, content: "Pending prompt" }, { initialRows });
    const prompt = () => view.node.querySelector(".conversation-queued-tail .message-slot")!;
    const start = 1_000 + (initialRows - 1) * 100;
    view.resizeBeforeMeasurement(start + 600);
    view.notifyMeasurement(view.node.querySelector(".session-conversation-page")!);
    view.settle();
    fireEvent.wheel(view.node, { deltaY: -300 });
    fireEvent.scroll(view.node);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(prompt().getBoundingClientRect().top).toBe(-100);
    fireEvent.mouseDown(prompt(), { button: 0 });
    view.node.scrollTop = start + (end ? 400 : 150);
    view.appendToA(300, undefined, false);
    expect(!!view.node.querySelector(".virtualized-message-list")).toBe(initialRows >= 29);
    expect.soft(view.node.scrollTop).toBe(start + 300 + (end ? 400 : 150));
    fireEvent.mouseUp(document);
    fireEvent.scroll(view.node);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(prompt().getBoundingClientRect().top).toBe(end ? -400 : -150);
    expect(view.liveTailPinned).toBe(end);
  });

  it("compensates earlier page growth once while reading a queued prompt", () => {
    const view = renderSwitchingConversation(false, undefined, { queued: true, content: "Pending prompt" });
    view.prependToA(100, true, 8);
    view.resizeBeforeMeasurement(1_700);
    view.notifyMeasurement(view.node.querySelector(".session-conversation-page")!);
    view.settle();
    fireEvent.wheel(view.node, { deltaY: -300 });
    fireEvent.scroll(view.node);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(view.node.querySelectorAll(".virtualized-message-page")).toHaveLength(2);
    const prompt = view.node.querySelector(".conversation-queued-tail .message-slot")!;
    expect(prompt.getBoundingClientRect().top).toBe(-100);
    view.resizeEarlierSlot(180, 80, () =>
      view.notifyMeasurement(view.node.querySelector(".session-conversation-page")!));
    view.settle();
    expect(prompt.getBoundingClientRect().top).toBe(-100);
    expect(view.liveTailPinned).toBe(false);

    // Once the reader scrolls back, the list owns page corrections again.
    fireEvent.wheel(view.node, { deltaY: -400 });
    fireEvent.scroll(view.node);
    const row = view.node.querySelector('[data-message-id="message-a"]')!;
    expect(row.getBoundingClientRect().top).toBe(-700);
    view.resizeEarlierSlot(240, 60, () =>
      view.notifyMeasurement(view.node.querySelector(".session-conversation-page")!));
    view.settle();
    expect(row.getBoundingClientRect().top).toBe(-700);
  });

  describe.each([true, false])("departure at the live tail (ordinary=%s)", (ordinary) => {
    it.each([true, false])("retires the removed prompt fallback on a drag before retry (scroll first=%s)", (scrollFirst) => {
      const view = renderSwitchingConversation(ordinary, undefined, { queued: true, content: "Pending prompt" });
      view.resizeBeforeMeasurement(1_600);
      view.notifyMeasurement(view.node.querySelector(".session-conversation-page")!);
      view.settle();
      fireEvent.wheel(view.node, { deltaY: -300 });
      fireEvent.scroll(view.node);
      expect(view.node.scrollTop).toBe(1_100);
      view.select("b");
      view.settle();
      view.removeQueuedPrompt(600);
      view.select("a");
      expect(view.node.scrollTop).toBe(800);
      fireEvent.mouseDown(view.node, { button: 0 });
      view.node.scrollTop = 600;
      view.writes.length = 0;
      if (scrollFirst) fireEvent.scroll(view.node);
      view.nextFrame();
      expect(view.writes).not.toContain(800);
      expect(view.node.scrollTop).toBe(600);
      fireEvent.mouseUp(document);
      fireEvent.scroll(view.node);
      view.select("b");
      view.settle();
      view.select("a");
      view.settle();
      expect(view.node.scrollTop).toBe(600);
      expect(view.liveTailPinned).toBe(false);
    });

    it.each(["inactive", "late growth", "moved", "removed", "viewport", "drag from message", "delivered", "delivered while reading"])(
      "returns to the same line inside a queued prompt or its numeric fallback (%s)", (order) => {
        const view = renderSwitchingConversation(ordinary, undefined, { queued: true, content: "Pending prompt" });
        const prompt = () => view.node.querySelector(".conversation-queued-tail .message-slot")!;
        view.resizeBeforeMeasurement(1_600);
        view.notifyMeasurement(view.node.querySelector(".session-conversation-page")!);
        view.settle();
        expect(view.node.scrollTop).toBe(1_400);
        fireEvent.wheel(view.node, { deltaY: order === "drag from message" ? -720 : -300 });
        fireEvent.scroll(view.node);
        if (order === "drag from message") {
          view.select("b");
          view.settle();
          view.select("a");
          view.settle();
          expect(view.node.scrollTop).toBe(680);
          fireEvent.mouseDown(view.node, { button: 0 });
          view.node.scrollTop = 1_100;
          fireEvent.scroll(view.node);
          fireEvent.mouseUp(document);
        }
        expect(view.node.scrollTop).toBe(1_100);
        expect(prompt().getBoundingClientRect().top).toBe(-100);
        if (order === "drag from message") {
          view.resizeViewport(550);
          expect(view.node.scrollTop).toBe(1_050);
          view.resizeViewport(450);
          expect(view.node.scrollTop).toBe(1_100);
          view.appendToA(90);
          expect.soft(view.node.scrollTop).toBe(1_190);
        }
        if (order === "delivered while reading") {
          view.deliverPromptAfterOutput(300);
          view.settle();
          expect.soft(view.node.scrollTop).toBe(1_400);
        }
        view.select("b");
        view.settle();
        if (order === "delivered") view.deliverPromptAfterOutput(300);
        if (order === "viewport") view.resizeViewport(550);
        if (order === "removed") {
          view.removeQueuedPrompt(600);
          view.appendToA(700);
        } else if (order === "inactive") {
          view.appendToA(300);
        }
        view.select("a");
        view.settle();
        if (order === "viewport") {
          expect(view.node.scrollTop).toBe(1_050);
          view.resizeViewport(450);
        }
        if (order === "moved") {
          fireEvent.mouseDown(prompt(), { button: 0 });
          view.node.scrollTop = 1_150;
          fireEvent.mouseUp(document);
        }
        if (order === "late growth" || order === "moved") view.appendToA(300);
        const depth = order === "moved" ? 150 : 100;
        const start = order === "drag from message" ? 1_090 : order === "viewport" ? 1_000 : 1_300;
        expect(view.node.scrollTop).toBe(order === "removed" ? 1_100 : start + depth);
        if (order.startsWith("delivered")) {
          expect(view.node.querySelector('[data-message-id="prompt-a"]')!.getBoundingClientRect().top).toBe(-depth);
          expect(view.saved.anchor).toEqual({ messageId: "prompt-a", viewportOffsetPx: -depth });
        } else if (order !== "removed") expect(prompt().getBoundingClientRect().top).toBe(-depth);
        expect(view.liveTailPinned).toBe(false);
      },
    );

    it.each(["scroll", "release", "measurement", "late frame", "end"])(
      "uses the final position of a multi-frame thumb drag after growth (%s)", (order) => {
        const view = renderSwitchingConversation(ordinary, undefined, undefined, { withHistory: true });
        view.resizeBeforeMeasurement(2_000);
        Object.defineProperty(view.node, "offsetWidth", { value: view.node.clientWidth + 16 });
        fireEvent.mouseDown(view.node, { button: 0, clientX: 1_008, clientY: 90 });
        view.node.scrollTop = 1_471;
        fireEvent.scroll(view.node);
        expect(view.liveTailPinned).toBe(false);
        const atEnd = order === "end";
        const release = () => fireEvent.mouseUp(document, { button: 0, clientX: 1_008, clientY: 190 });
        if (order === "late frame") release();
        view.node.scrollTop = atEnd ? 1_800 : 1_797;
        if (order === "measurement") {
          view.notifyMeasurement();
          view.settle(false);
        }
        if (order === "scroll") fireEvent.scroll(view.node);
        if (order !== "late frame") release();
        if (order !== "scroll") fireEvent.scroll(view.node);
        view.settle();
        expect.soft(view.liveTailPinned).toBe(atEnd);
        view.select("b");
        view.settle();
        view.appendToA();
        view.select("a");
        view.settle();
        expect(view.node.scrollTop).toBe(atEnd ? 1_890 : 1_797);
        expect(view.liveTailPinned).toBe(atEnd);
      },
    );

    it.each(["track", "drag", "release first", "measurement first", "late frame"])(
      "keeps a downward scrollbar move into newly available space (%s)", (order) => {
        const view = renderSwitchingConversation(ordinary, undefined, undefined, { withHistory: true });
        expect(view.liveTailPinned).toBe(true);
        expect(view.node.scrollTop).toBe(800);
        view.resizeBeforeMeasurement(2_000);
        Object.defineProperty(view.node, "offsetWidth", { value: view.node.clientWidth + 16 });
        const press = { button: 0, clientX: 1_008, clientY: 90 };
        const release = { ...press, clientY: 148 };
        fireEvent.mouseDown(view.node, order === "track" ? release : press);
        const landing = order === "late frame" ? 1_797 : 1_471;
        if (order === "late frame") fireEvent.mouseUp(document, { ...release, clientY: 175 });
        if (order !== "track") view.node.scrollTop = landing;
        expect(view.node.scrollTop).toBe(landing);
        if (order === "measurement first") {
          view.notifyMeasurement();
          view.settle(false);
          expect(view.node.scrollTop).toBe(landing);
        }
        if (order !== "release first") fireEvent.scroll(view.node);
        if (order !== "late frame") fireEvent.mouseUp(document, release);
        expect.soft(view.liveTailPinned).toBe(false);
        if (order === "release first") fireEvent.scroll(view.node);
        if (order !== "measurement first") view.notifyMeasurement();
        view.settle();
        expect.soft(view.node.scrollTop).toBe(landing);
        view.select("b");
        view.settle();
        view.appendToA();
        view.select("a");
        view.settle();
        expect(view.node.scrollTop).toBe(landing);
        expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -landing });
        expect(view.liveTailPinned).toBe(false);
      },
    );

    it("keeps following through an undelivered pin and more growth with the thumb held", () => {
      const view = renderSwitchingConversation(ordinary, undefined, undefined, { withHistory: true });
      Object.defineProperty(view.node, "offsetWidth", { value: view.node.clientWidth + 16 });
      const press = { button: 0, clientX: 1_008, clientY: 165 };
      fireEvent.mouseDown(view.node, press);
      view.appendToA(90, undefined, false);
      expect(view.node.scrollTop).toBe(890);
      view.resizeBeforeMeasurement(1_200);
      fireEvent.mouseUp(document, press);
      fireEvent.scroll(view.node);
      view.notifyMeasurement();
      view.settle();
      expect(view.liveTailPinned).toBe(true);
      expect(view.node.scrollTop).toBe(1_000);
    });

    it.each(["scroll first", "departure first"])(
      "follows a native track press from a temporary landing (%s)", (order) => {
        const view = returnToDetachedConversation(ordinary, undefined, { withHistory: true });
        view.select("b");
        view.settle();
        const publish = view.deferInactiveRows(true);
        view.stageHeightOfA(300);
        view.select("a");
        expect(view.node.scrollTop).toBe(100);
        view.resizeBeforeMeasurement(350);
        Object.defineProperty(view.node, "offsetWidth", { value: view.node.clientWidth + 16 });
        fireEvent.mouseDown(view.node, { button: 0, clientX: 1_008, clientY: 180 });
        expect(view.node.scrollTop).toBe(150);
        if (order === "scroll first") fireEvent.scroll(view.node);
        view.select("b");
        view.settle();
        publish();
        view.appendToA(90);
        view.select("a");
        view.settle();
        expect.soft(view.liveTailPinned).toBe(true);
        expect(view.node.scrollTop).toBe(890);
      },
    );

    it.each(["scroll first", "departure first", "pointer", "correction", "newer history"])(
      "measures manual movement from the temporary landing while waiting for a row (%s)", (order) => {
        const view = returnToDetachedConversation(ordinary);
        if (order === "newer history") view.setHasNewerHistory(true);
        view.select("b");
        view.settle();
        const publish = view.deferInactiveRows(true);
        view.stageHeightOfA(300);
        view.select("a");
        expect(view.node.scrollTop).toBe(100);
        view.resizeBeforeMeasurement(350);
        if (order === "pointer") {
          fireEvent.mouseDown(view.node, { button: 0 });
        } else {
          fireEvent.touchStart(view.node, { touches: [{ clientY: 100 }] });
          fireEvent.touchMove(view.node, { touches: [{ clientY: 50 }] });
        }
        view.node.scrollTop = 150;
        if (order === "correction") markMessageStackVirtualizerPositionCorrection(view.node, 150);
        if (order === "scroll first") fireEvent.scroll(view.node);
        view.select("b");
        view.settle();
        publish();
        view.appendToA(90);
        view.select("a");
        view.settle();
        const follow = order !== "correction" && order !== "newer history";
        expect.soft(view.liveTailPinned).toBe(follow);
        expect(view.node.scrollTop).toBe(follow ? 890 : 150);
      },
    );

    it.each(["scroll first", "departure first", "unowned", "correction", "newer history"])(
      "follows new output only after a touch scroll to the end (%s)", (order) => {
        const view = returnToDetachedConversation(ordinary);
        if (order === "newer history") view.setHasNewerHistory(true);
        if (order !== "unowned") {
          fireEvent.touchStart(view.node, { touches: [{ clientY: 150 }] });
          fireEvent.touchMove(view.node, { touches: [{ clientY: 30 }] });
        }
        view.node.scrollTop = 800;
        if (order === "correction") markMessageStackVirtualizerPositionCorrection(view.node, 800);
        if (order === "scroll first") fireEvent.scroll(view.node);
        view.select("b");
        view.settle();
        view.appendToA(90);
        view.select("a");
        view.settle();
        const follow = order === "scroll first" || order === "departure first";
        expect.soft(view.node.scrollTop).toBe(follow ? 890 : 800);
        expect(view.liveTailPinned).toBe(follow);
      },
    );
  });

  for (const order of ["scroll first", "prefix first", "departure before scroll"]) {
    it.each(["early release", "late press", "later move", "unloaded newer"])(
      `keeps measured pointer ownership through a history prefix correction (%s, ${order})`, (gesture) => {
        const view = returnToDetachedConversation(false, undefined, { withHistory: true });
        view.prependToA(100);
        view.select("b");
        view.settle();
        view.select("a");
        view.settle();
        if (gesture === "unloaded newer") view.setHasNewerHistory(true);
        const slot = view.node.querySelector('[data-message-id="message-a"]')!;
        const article = slot.querySelector("article")!;
        expect(view.node.scrollTop).toBe(780);
        if (gesture !== "late press") fireEvent.mouseDown(article, { button: 0 });
        view.node.scrollTop = 900;
        view.notifyMeasurement(slot);
        if (gesture === "late press") fireEvent.mouseDown(article, { button: 0 });
        if (gesture === "early release") fireEvent.mouseUp(article, { button: 0 });
        if (gesture === "later move") view.node.scrollTop = 820;
        if (order === "scroll first") fireEvent.scroll(view.node);
        view.setHistoryStart(1);
        if (order === "prefix first") fireEvent.scroll(view.node);
        if (gesture !== "early release") fireEvent.mouseUp(article, { button: 0 });
        view.select("b");
        view.settle();
        view.appendToA(90);
        view.select("a");
        view.settle();
        const row = view.node.querySelector('[data-message-id="message-a"]')!;
        const follow = gesture === "early release";
        expect.soft(view.liveTailPinned).toBe(follow);
        expect(row.getBoundingClientRect().top).toBe(follow ? -890 : gesture === "later move" ? -720 : -800);
      },
    );
  }

  it.each([true, false])("recovers a measured drag clamped before a prefix change (growing=%s)", (growing) => {
    const view = returnToDetachedConversation(false, undefined, { withHistory: true });
    view.prependToA(100);
    if (!growing) view.setHistoryStart(1);
    view.settle();
    const slot = view.node.querySelector('[data-message-id="message-a"]')!;
    const article = slot.querySelector("article")!;
    fireEvent.mouseDown(article, { button: 0 });
    view.node.scrollTop = view.node.scrollHeight - 300;
    view.notifyMeasurement(slot);
    expect(slot.getBoundingClientRect().top).toBe(-700);
    view.resizeBeforeMeasurement(990);
    expect(slot.getBoundingClientRect().top).toBe(-690);
    view.setHistoryStart(growing ? 1 : 0);
    fireEvent.scroll(view.node);
    fireEvent.mouseUp(article, { button: 0 });
    view.resizeBeforeMeasurement(1_100);
    const mounted = view.node.querySelector('[data-message-id="message-a"]')!;
    view.notifyMeasurement(mounted);
    view.settle();
    expect(mounted.getBoundingClientRect().top).toBe(-700);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([false, true])("keeps the reader across the final older page (moved=%s)", (moved) => {
    const view = renderSwitchingConversation("history", undefined, undefined, { withHistory: true });
    const row = () => view.node.querySelector('[data-message-id="message-a"]')!;
    fireEvent.wheel(view.node, { deltaY: -100 });
    view.node.scrollTop = view.historyPrefix + 580;
    fireEvent.scroll(view.node);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(row().getBoundingClientRect().top).toBeCloseTo(-580);
    if (moved) view.node.scrollTop -= 80;
    const offset = moved ? -500 : -580;
    view.publishLastPage();
    view.notifyMeasurement(view.node.querySelector(".session-conversation-page")!);
    view.settle();
    expect.soft(row().getBoundingClientRect().top).toBeCloseTo(offset);
    view.select("b");
    view.settle();
    view.appendToA();
    view.select("a");
    view.settle();
    expect(row().getBoundingClientRect().top).toBeCloseTo(offset);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each(["shrinks", "grows"])("restores a mounted message when the first history prefix %s", (change) => {
    const view = returnToDetachedConversation(false, undefined, { withHistory: true });
    view.appendToA(1_000, change === "grows" ? "incoming output\n".repeat(40) : undefined);
    view.select("b");
    view.settle();
    view.setHistoryStart(5);
    view.select("a");
    const prefix = view.node.scrollHeight - 2_000;
    if (change === "grows") expect(prefix).toBeGreaterThan(1_000);
    else expect(prefix).toBeLessThan(1_000);
    const row = view.node.querySelector('[data-message-id="message-a"]')!;
    expect(row.getBoundingClientRect().top).toBe(-680);
    view.settle();
    expect(row.getBoundingClientRect().top).toBe(-680);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each(["scroll", "measure then scroll", "scroll then measure", "moved"])(
    "delivers a history prefix scroll after content grows while waiting for a row (%s)", (order) => {
      const moved = order === "moved";
      const view = returnToDetachedConversation(false, undefined, { withHistory: true });
      view.appendToA(100);
      view.select("b");
      view.settle();
      const publish = view.deferInactiveRows(true);
      view.setHistoryStart(1);
      view.select("a");
      view.settle();
      if (order.includes("measure")) view.resizeViewport(201);
      const before = view.node.scrollTop;
      view.setHistoryStart(0);
      expect(view.node.scrollTop).toBeLessThan(before);
      const corrected = view.node.scrollTop;
      view.resizeBeforeMeasurement(2_000);
      if (moved) view.node.scrollTop = 320;
      if (order === "measure then scroll") view.notifyMeasurement();
      fireEvent.scroll(view.node);
      if (order === "scroll then measure") view.notifyMeasurement();
      if (order.includes("measure")) view.settle(false);
      expect(view.node.scrollTop).toBe(moved ? 320 : corrected);
      view.writes.length = 0;
      publish();
      view.settle();
      if (moved) expect(view.writes.every(top => top === 320)).toBe(true);
      const row = view.node.querySelector('[data-message-id="message-a"]')!;
      expect(row.getBoundingClientRect().top).toBe(moved ? -320 : -680);
      expect(view.liveTailPinned).toBe(false);
    },
  );

  it.each(["scroll first", "frame first", "moved"])(
    "keeps a history prefix correction before the first fallback frame (%s)", (order) => {
      const view = returnToDetachedConversation(false, undefined, { withHistory: true });
      view.appendToA(100);
      view.select("b");
      view.settle();
      const publish = view.deferInactiveRows(true);
      view.setHistoryStart(1);
      view.select("a");
      const temporary = view.node.querySelector('[data-message-id="other-a"]')!;
      const offset = temporary.getBoundingClientRect().top;
      view.setHistoryStart(0);
      const corrected = view.node.scrollTop;
      expect(corrected).toBeLessThan(680);
      expect(temporary.getBoundingClientRect().top).toBe(offset);
      view.resizeBeforeMeasurement(2_000);
      if (order === "moved") view.node.scrollTop = 320;
      view.writes.length = 0;
      if (order === "scroll first") fireEvent.scroll(view.node);
      view.settle(false);
      if (order !== "scroll first") fireEvent.scroll(view.node);
      expect.soft(view.writes).toEqual([]);
      expect.soft(view.node.scrollTop).toBe(order === "moved" ? 320 : corrected);
      publish();
      view.settle();
      const row = view.node.querySelector('[data-message-id="message-a"]')!;
      expect(row.getBoundingClientRect().top).toBe(order === "moved" ? -320 : -680);
      expect(view.liveTailPinned).toBe(false);
    },
  );

  it.each([1, 8])("preserves the temporary offset when prepending history before a missing row arrives (%i)", (count) => {
    const view = returnToDetachedConversation(false, undefined, { withHistory: true });
    view.resize(2_400, false);
    view.node.scrollTop = 1_800;
    fireEvent.scroll(view.node);
    view.select("b");
    view.settle();
    const publish = view.deferInactiveRows(true);
    view.setHistoryStart(count);
    view.select("a");
    const temporary = view.node.querySelector('[data-message-id="other-a"]')!;
    const offset = temporary.getBoundingClientRect().top;
    view.prependToA(100 * count, true, count);
    const current = view.node.querySelector('[data-message-id="other-a"]')!;
    expect(current.getBoundingClientRect().top).toBe(offset);
    publish();
    view.settle();
    const row = view.node.querySelector('[data-message-id="message-a"]')!;
    expect(row.getBoundingClientRect().top).toBe(-1_800);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([false, true])("keeps the intended point for a missing row during prefix growth (moved=%s)", (moved) => {
    const view = returnToDetachedConversation(false, undefined, { withHistory: true });
    view.appendToA(100);
    view.select("b");
    view.settle();
    const publish = view.deferInactiveRows(true);
    view.stageHeightOfA(300);
    view.select("a");
    expect(view.node.scrollTop).toBe(100);
    view.resizeBeforeMeasurement(600);
    if (moved) view.node.scrollTop = 80;
    view.setHistoryStart(1);
    const prefixHeight = view.node.scrollHeight - 600;
    expect(prefixHeight).toBeGreaterThan(0);
    expect(view.node.scrollTop).toBe(prefixHeight + (moved ? 80 : 100));
    view.writes.length = 0;
    view.settle(false);
    expect(view.writes).toEqual([]);
    expect(view.node.scrollTop).toBe(prefixHeight + (moved ? 80 : 100));
    publish();
    view.settle();
    const row = view.node.querySelector('[data-message-id="message-a"]')!;
    expect(row.getBoundingClientRect().top).toBe(moved ? -80 : -680);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each([false, true])("keeps the loading image depth through a history prefix correction (held=%s)", (held) => {
    let loaded = true;
    const view = returnToDetachedConversation(false, <img alt="preview" ref={(image) => {
      if (image) Object.defineProperty(image, "complete", { configurable: true, get: () => loaded });
    }} />, { withHistory: true });
    view.select("b");
    view.settle();
    loaded = false;
    view.stageHeightOfA(300);
    view.appendToA(1_000);
    view.setHistoryStart(1);
    view.select("a");
    view.settle();
    const before = view.node.scrollTop;
    expect(before).toBeGreaterThan(100);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -680 });
    if (held) fireEvent.touchStart(view.node, { touches: [{ clientY: 100 }] });
    view.setHistoryStart(0);
    if (held) {
      expect(view.node.scrollTop).toBe(before);
      act(() => vi.runOnlyPendingTimers());
    }
    expect(view.node.scrollTop).toBe(100);
    expect.soft(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -680 });
    view.select("b");
    view.settle();
    loaded = true;
    view.stageHeightOfA(2_000);
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(680);
    expect(view.liveTailPinned).toBe(false);
  });

  it.each(["scroll first", "departure first", "stationary", "move before correction"])(
    "distinguishes a touch arrival from an undelivered history prefix correction (%s)", (order) => {
      const view = returnToDetachedConversation(false, undefined, { withHistory: true });
      view.prependToA(100);
      view.setHistoryStart(1);
      fireEvent.scroll(view.node);
      expect(view.node.scrollTop).toBeGreaterThan(780);
      if (order === "move before correction") view.node.scrollTop -= 80;
      view.setHistoryStart(0);
      const correctedTop = order === "move before correction" ? 700 : 780;
      expect(view.node.scrollTop).toBe(correctedTop);
      const follow = order === "scroll first" || order === "departure first";
      if (follow) {
        fireEvent.touchStart(view.node, { touches: [{ clientY: 150 }] });
        fireEvent.touchMove(view.node, { touches: [{ clientY: 30 }] });
        view.node.scrollTop = 900;
      }
      if (order === "scroll first") fireEvent.scroll(view.node);
      view.select("b");
      view.settle();
      view.appendToA(90);
      view.select("a");
      view.settle();
      expect.soft(view.liveTailPinned).toBe(follow);
      expect(view.node.scrollTop).toBe(follow ? 990 : correctedTop);
    },
  );

  it("keeps a marked prefix correction detached while a selection is held", () => {
    const view = returnToShortConversation();
    view.resizeViewport(3_020);
    expect(view.liveTailPinned).toBe(false);
    const article = view.node.querySelector("article")!;
    fireEvent.mouseDown(article, { button: 0 });
    view.resizeEarlierSlot(180, 80, () => {
      view.node.scrollTop = 860;
      markMessageStackVirtualizerPositionCorrection(view.node, view.node.scrollTop);
    });
    fireEvent.scroll(view.node);
    fireEvent.mouseUp(article, { button: 0 });
    expect(view.liveTailPinned).toBe(false);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -680 });
  });

  it("does not count prepend height as downward motion during an upward drag near the end", () => {
    const { view, finish } = returnToLoadingImage(false, 0);
    const article = view.node.querySelector("article")!;
    expect(view.node.scrollTop).toBe(100);
    fireEvent.mouseDown(article, { button: 0 });
    view.node.scrollTop = 99;
    view.prependToA(80, false);
    expect(view.node.scrollTop).toBe(179);
    fireEvent.scroll(view.node);
    fireEvent.mouseUp(article, { button: 0 });
    expect(view.liveTailPinned).toBe(false);
    finish(1_080);
    expect(view.node.scrollTop).toBe(179);
  });

  it.each(["drag", "remount", "unowned", "newer history", "stationary"])(
    "distinguishes a drag to the end from the prepend correction (%s)", (action) => {
      const { view, finishWithoutResize } = returnToLoadingImage(false, 90);
      if (action === "newer history") view.setHasNewerHistory(true);
      const article = view.node.querySelector("article")!;
      if (action !== "unowned") fireEvent.mouseDown(article, { button: 0 });
      if (action !== "stationary") view.node.scrollTop = 190;
      view.writes.length = 0;
      view.prependToA(80, false, action === "remount" ? 8 : 1);
      const expected = action === "stationary" ? 180 : 270;
      expect.soft(view.writes.every((value) => value === expected)).toBe(true);
      expect(view.node.scrollTop).toBe(expected);
      fireEvent.scroll(view.node);
      if (action !== "unowned") fireEvent.mouseUp(article, { button: 0 });
      const follows = action === "drag" || action === "remount";
      expect.soft(view.liveTailPinned).toBe(follows);
      // The image can be on the second page after the prepend.
      view.resizeBeforeMeasurement(1_170);
      view.notifyMeasurement(view.node.querySelector('[data-message-id="message-a"]')!);
      finishWithoutResize("load");
      expect(view.node.scrollTop).toBe(follows ? 970 : action === "stationary" ? 760 : 270);
      expect(view.liveTailPinned).toBe(follows);
    },
  );

  describe.each([false, true])("drag during a pending return (ordinary=%s)", (ordinary) => {
    it.each(["measurement", "scroll", "unowned"])("follows only an owned drag to the end (%s)", (first) => {
      const { view, finish } = returnToLoadingImage(ordinary, 90);
      expect(view.node.scrollTop).toBe(100);
      const article = view.node.querySelector("article")!;
      const drag = first !== "unowned";
      if (drag) fireEvent.mouseDown(article, { button: 0 });
      view.node.scrollTop = 190;
      if (first === "scroll") fireEvent.scroll(view.node);
      view.notifyMeasurement();
      if (first !== "scroll") fireEvent.scroll(view.node);
      if (drag) fireEvent.mouseUp(article, { button: 0 });
      expect.soft(view.liveTailPinned).toBe(drag);
      finish();
      expect(view.node.scrollTop).toBe(drag ? 890 : 190);
      expect(view.liveTailPinned).toBe(drag);
    });
  });

  it.each([false, true])("keeps the unreachable anchor when switching tabs during the clamp (ordinary=%s)", (ordinary) => {
    const view = returnToDetachedConversation(ordinary);
    view.resize(875, true);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(675);
    view.resize(1_000, true);
    expect(view.node.scrollTop).toBe(680);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -680 });
    expect(view.saved.shouldStick).toBe(false);
  });

  it.each([false, true])("keeps the anchor when leaving before regrowth is measured (ordinary=%s)", (ordinary) => {
    const view = renderSwitchingConversation(ordinary);
    fireEvent.wheel(view.node, { deltaY: -120 });
    fireEvent.scroll(view.node);
    view.resize(875, true);
    view.resizeBeforeMeasurement(1_000);
    view.select("b");
    view.settle();
    view.select("a");
    view.settle();
    expect(view.node.scrollTop).toBe(680);
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -680 });
  });

  it("cancels pending bottom follow on a zero-movement historical-window event", () => {
    const view = renderSwitchingConversation(true);
    view.requestFollow();
    view.setHasNewerHistory(true);
    view.capture();
    expect(view.saved.anchor).toEqual({ messageId: "message-a", viewportOffsetPx: -800 });
    fireEvent.scroll(view.node);
    expect(view.followIntent).toBe(false);
    expect(view.liveTailPinned).toBe(false);
    view.resizeBeforeMeasurement(1_100);
    view.settle();
    expect(view.node.scrollTop).toBe(800);
    expect(view.saved.shouldStick).toBe(false);
    view.setHasNewerHistory(false);
    view.settle();
    expect(view.node.scrollTop).toBe(800);
    expect(view.liveTailPinned).toBe(false);
  });

  it("keeps requested bottom follow through a zero-movement event after a clamp", () => {
    const view = renderSwitchingConversation(true);
    fireEvent.wheel(view.node, { deltaY: -120 });
    fireEvent.scroll(view.node);
    view.resize(875, true);
    view.end();
    view.requestFollow();
    fireEvent.scroll(view.node);
    expect(view.followIntent).toBe(true);
    expect(view.liveTailPinned).toBe(true);
    view.resize(1_000, true);
    expect(view.node.scrollTop).toBe(800);
    expect(view.saved.shouldStick).toBe(true);
  });
});
