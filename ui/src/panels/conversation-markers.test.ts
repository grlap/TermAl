import { describe, expect, it, vi } from "vitest";
import { act, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { createElement, useEffect, useRef } from "react";

import {
  ConversationMarkerFloatingWindow,
  findActivatableConversationMarkerContextMenuTrigger,
  findMountedConversationMessageSlot,
  groupConversationMarkersByMessageId,
  sortConversationMarkersForNavigation,
  useConversationMarkerJump,
} from "./conversation-markers";
import { DEFAULT_CONVERSATION_MARKER_COLOR } from "../conversation-marker-colors";
import type { ConversationMarker, Message } from "../types";
import type { VirtualizedConversationMessageListHandle } from "./virtualized-conversation-types";

function makeMessage(id: string): Message {
  return {
    id,
    timestamp: "2026-05-02 10:00:00",
    author: "assistant",
    type: "text",
    text: `Message ${id}`,
  };
}

function makeMarker(
  id: string,
  overrides: Partial<ConversationMarker> = {},
): ConversationMarker {
  return {
    id,
    sessionId: "session-1",
    kind: "custom",
    name: `Marker ${id}`,
    body: null,
    color: "#8ab4f8",
    messageId: "message-1",
    messageIndexHint: 0,
    endMessageId: null,
    endMessageIndexHint: null,
    createdAt: "2026-05-02 10:00:00",
    updatedAt: "2026-05-02 10:00:00",
    createdBy: "user",
    ...overrides,
  };
}

type MarkerJumpApi = ReturnType<typeof useConversationMarkerJump>;

function makeVirtualizerHandle(
  jumpToMessageId: VirtualizedConversationMessageListHandle["jumpToMessageId"] =
    vi.fn(() => true),
): VirtualizedConversationMessageListHandle {
  let userScrollGeneration = 0;
  return {
    beginUserScrollNavigation: vi.fn(() => {
      userScrollGeneration += 1;
      return userScrollGeneration;
    }),
    getUserScrollGeneration: vi.fn(() => userScrollGeneration),
    getLayoutSnapshot: vi.fn(),
    getViewportSnapshot: vi.fn(),
    jumpToMessageId,
    jumpToMessageIndex: vi.fn(() => false),
  } as unknown as VirtualizedConversationMessageListHandle;
}

function MarkerJumpHarness({
  historyWindowKey = "window-1",
  messageStartIndex = 500,
  onMissingMessageJump,
  onReady,
  requestMarkerHistoryAround,
  scrollRoot,
  sessionId,
  virtualizerHandle,
}: {
  historyWindowKey?: string;
  messageStartIndex?: number;
  onMissingMessageJump?: () => boolean;
  onReady: (api: MarkerJumpApi) => void;
  requestMarkerHistoryAround?: (position: number) => Promise<boolean>;
  scrollRoot: HTMLElement;
  sessionId: string;
  virtualizerHandle: VirtualizedConversationMessageListHandle;
}) {
  const scrollContainerRef = useRef<HTMLElement | null>(scrollRoot);
  const virtualizerHandleRef =
    useRef<VirtualizedConversationMessageListHandle | null>(virtualizerHandle);
  scrollContainerRef.current = scrollRoot;
  virtualizerHandleRef.current = virtualizerHandle;
  const api = useConversationMarkerJump({
    historyWindowKey,
    messageStartIndex,
    onMissingMessageJump,
    onConversationSearchItemMount: () => {},
    requestMarkerHistoryAround,
    scrollContainerRef,
    sessionId,
    virtualizerHandleRef,
  });

  useEffect(() => {
    onReady(api);
  }, [api, onReady]);

  return null;
}

function createDeferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((resolvePromise, rejectPromise) => {
    resolve = resolvePromise;
    reject = rejectPromise;
  });
  return { promise, reject, resolve };
}

function installManualAnimationFrames({
  cancelRemovesCallbacks = true,
}: {
  cancelRemovesCallbacks?: boolean;
} = {}) {
  const originalRequestAnimationFrame = window.requestAnimationFrame;
  const originalCancelAnimationFrame = window.cancelAnimationFrame;
  const callbacks = new Map<number, FrameRequestCallback>();
  let nextFrameId = 1;

  window.requestAnimationFrame = vi.fn((callback: FrameRequestCallback) => {
    const frameId = nextFrameId;
    nextFrameId += 1;
    callbacks.set(frameId, callback);
    return frameId;
  }) as typeof window.requestAnimationFrame;
  window.cancelAnimationFrame = vi.fn((frameId: number) => {
    if (cancelRemovesCallbacks) {
      callbacks.delete(frameId);
    }
  }) as typeof window.cancelAnimationFrame;

  return {
    callbacks,
    flushNextFrame() {
      const next = callbacks.entries().next();
      if (next.done) {
        throw new Error("Expected a queued animation frame");
      }
      const [frameId, callback] = next.value;
      callbacks.delete(frameId);
      callback(0);
    },
    restore() {
      window.requestAnimationFrame = originalRequestAnimationFrame;
      window.cancelAnimationFrame = originalCancelAnimationFrame;
    },
  };
}

describe("conversation marker helpers", () => {
  it("groups markers by message id without reordering markers inside a group", () => {
    const first = makeMarker("marker-1", { messageId: "message-1" });
    const second = makeMarker("marker-2", { messageId: "message-2" });
    const third = makeMarker("marker-3", { messageId: "message-1" });

    const grouped = groupConversationMarkersByMessageId([first, second, third]);

    expect(grouped.get("message-1")).toEqual([first, third]);
    expect(grouped.get("message-2")).toEqual([second]);
  });

  it("finds mounted message slots by search item key within the supplied root", () => {
    const root = document.createElement("section");
    const outside = document.createElement("div");
    const matching = document.createElement("article");
    const unrelated = document.createElement("article");

    outside.dataset.sessionSearchItemKey = "message:message-1";
    matching.dataset.sessionSearchItemKey = "message:message-1";
    unrelated.dataset.sessionSearchItemKey = "message:message-2";
    root.append(unrelated, matching);
    document.body.append(outside);

    try {
      expect(findMountedConversationMessageSlot("message-1", root)).toBe(
        matching,
      );
      expect(findMountedConversationMessageSlot("message-2", root)).toBe(
        unrelated,
      );
      expect(findMountedConversationMessageSlot("missing", root)).toBeNull();
    } finally {
      outside.remove();
    }
  });

  it("uses the document as the default mounted-slot lookup root", () => {
    const matching = document.createElement("article");
    const unrelated = document.createElement("article");
    matching.dataset.sessionSearchItemKey = "message:message-1";
    unrelated.dataset.sessionSearchItemKey = "message:message-2";
    document.body.append(unrelated, matching);

    try {
      expect(findMountedConversationMessageSlot("message-1")).toBe(matching);
      expect(findMountedConversationMessageSlot("message-2")).toBe(unrelated);
      expect(findMountedConversationMessageSlot("missing")).toBeNull();
    } finally {
      matching.remove();
      unrelated.remove();
    }
  });

  it.each([
    ["button", () => document.createElement("button")],
    [
      "link",
      () => {
        const link = document.createElement("a");
        link.href = "https://example.test";
        return link;
      },
    ],
    ["input", () => document.createElement("input")],
    ["select", () => document.createElement("select")],
    ["option", () => document.createElement("option")],
    ["textarea", () => document.createElement("textarea")],
    [
      "contenteditable",
      () => {
        const editable = document.createElement("span");
        editable.setAttribute("contenteditable", "true");
        return editable;
      },
    ],
    [
      "empty contenteditable",
      () => {
        const editable = document.createElement("span");
        editable.setAttribute("contenteditable", "");
        return editable;
      },
    ],
    ["code", () => document.createElement("code")],
    ["pre", () => document.createElement("pre")],
    ["img", () => document.createElement("img")],
    ["picture", () => document.createElement("picture")],
    ["video", () => document.createElement("video")],
    ["audio", () => document.createElement("audio")],
    ["canvas", () => document.createElement("canvas")],
    [
      "svg",
      () => document.createElementNS("http://www.w3.org/2000/svg", "svg"),
    ],
    [
      "data-native-context-menu",
      () => {
        const customNative = document.createElement("span");
        customNative.dataset.nativeContextMenu = "true";
        return customNative;
      },
    ],
  ])("rejects nested %s controls inside custom marker-menu triggers", (
    _label,
    makeNativeTarget,
  ) => {
    const root = document.createElement("section");
    const trigger = document.createElement("span");
    const nativeTarget = makeNativeTarget();
    trigger.dataset.conversationMarkerMenuTrigger = "true";
    trigger.append(nativeTarget);
    root.append(trigger);

    expect(
      findActivatableConversationMarkerContextMenuTrigger(root, trigger),
    ).toBe(trigger);
    expect(
      findActivatableConversationMarkerContextMenuTrigger(root, nativeTarget),
    ).toBeNull();
  });

  it("sorts markers by mounted message order before persisted index hints", () => {
    const messages = [makeMessage("message-1"), makeMessage("message-2")];
    const later = makeMarker("marker-1", {
      messageId: "message-2",
      messageIndexHint: 0,
    });
    const earlier = makeMarker("marker-2", {
      messageId: "message-1",
      messageIndexHint: 99,
    });

    expect(
      sortConversationMarkersForNavigation([later, earlier], messages),
    ).toEqual([earlier, later]);
  });

  it("falls back to index hints, creation time, and id for stable navigation", () => {
    const newest = makeMarker("marker-c", {
      messageId: "missing-1",
      messageIndexHint: 5,
      createdAt: "2026-05-02 10:00:02",
    });
    const oldestById = makeMarker("marker-a", {
      messageId: "missing-2",
      messageIndexHint: 5,
      createdAt: "2026-05-02 10:00:01",
    });
    const oldestByIdAfter = makeMarker("marker-b", {
      messageId: "missing-3",
      messageIndexHint: 5,
      createdAt: "2026-05-02 10:00:01",
    });
    const earliestHint = makeMarker("marker-d", {
      messageId: "missing-4",
      messageIndexHint: 1,
      createdAt: "2026-05-02 10:00:03",
    });

    expect(
      sortConversationMarkersForNavigation(
        [newest, oldestByIdAfter, earliestHint, oldestById],
        [],
      ),
    ).toEqual([earliestHint, oldestById, oldestByIdAfter, newest]);
  });

  it("keeps off-window and resident markers in session order as history loads", () => {
    const messages = Array.from({ length: 8 }, (_, index) =>
      makeMessage(`message-${index}`),
    );
    const markers = [6, 1, 7, 4].map((index) =>
      makeMarker(`marker-${index}`, {
        messageId: `message-${index}`,
        messageIndexHint: index,
      }),
    );
    const expected = [markers[1], markers[3], markers[0], markers[2]];
    // The window may be at the tail, in the middle, or expanded to older history.
    for (const [start, end] of [[6, 8], [4, 7], [1, 8], [0, 8]]) {
      expect(
        sortConversationMarkersForNavigation(markers, messages.slice(start, end), start),
      ).toEqual(expected);
    }
    expect(markers.map((marker) => marker.id)).toEqual([
      "marker-6", "marker-1", "marker-7", "marker-4",
    ]);
  });

  it("recovers a marker jump after the virtualized target mounts on the second frame", () => {
    const frames = installManualAnimationFrames();
    const originalScrollIntoView = HTMLElement.prototype.scrollIntoView;
    const scrollIntoView = vi.fn();
    const scrollRoot = document.createElement("section");
    const virtualizerHandle = makeVirtualizerHandle();
    let markerJump: MarkerJumpApi | null = null;
    HTMLElement.prototype.scrollIntoView = function scrollIntoViewMock(
      this: HTMLElement,
      options?: ScrollIntoViewOptions,
    ) {
      scrollIntoView(this.dataset.sessionSearchItemKey, options);
    };

    try {
      render(
        createElement(MarkerJumpHarness, {
          onReady: (api) => {
            markerJump = api;
          },
          scrollRoot,
          sessionId: "session-1",
          virtualizerHandle,
        }),
      );

      act(() => {
        markerJump?.jumpToMarker(
          makeMarker("marker-1", { messageId: "message-1" }),
        );
      });

      expect(virtualizerHandle.jumpToMessageId).toHaveBeenCalledWith(
        "message-1",
        { align: "center", flush: true },
      );
      expect(scrollIntoView).not.toHaveBeenCalled();
      expect(frames.callbacks.size).toBe(1);

      act(() => {
        frames.flushNextFrame();
      });
      expect(scrollIntoView).not.toHaveBeenCalled();
      expect(frames.callbacks.size).toBe(1);

      const markerSlot = document.createElement("article");
      markerSlot.dataset.sessionSearchItemKey = "message:message-1";
      scrollRoot.append(markerSlot);
      act(() => {
        frames.flushNextFrame();
      });

      expect(scrollIntoView).toHaveBeenCalledWith("message:message-1", {
        block: "center",
        behavior: "auto",
      });
      expect(frames.callbacks.size).toBe(0);
    } finally {
      frames.restore();
      HTMLElement.prototype.scrollIntoView = originalScrollIntoView;
    }
  });

  it.each(["session", "navigation"])("ignores a delayed marker-jump correction after the %s changes", (change) => {
    const frames = installManualAnimationFrames({
      cancelRemovesCallbacks: false,
    });
    const originalScrollIntoView = HTMLElement.prototype.scrollIntoView;
    const scrollIntoView = vi.fn();
    const scrollRoot = document.createElement("section");
    const virtualizerHandle = makeVirtualizerHandle();
    let markerJump: MarkerJumpApi | null = null;
    HTMLElement.prototype.scrollIntoView = function scrollIntoViewMock(
      this: HTMLElement,
      options?: ScrollIntoViewOptions,
    ) {
      scrollIntoView(this.dataset.sessionSearchItemKey, options);
    };

    try {
      const { rerender } = render(
        createElement(MarkerJumpHarness, {
          onReady: (api) => {
            markerJump = api;
          },
          scrollRoot,
          sessionId: "session-1",
          virtualizerHandle,
        }),
      );

      act(() => {
        markerJump?.jumpToMarker(
          makeMarker("marker-1", { messageId: "shared-message" }),
        );
      });
      expect(frames.callbacks.size).toBe(1);

      if (change === "navigation") virtualizerHandle.beginUserScrollNavigation();
      rerender(
        createElement(MarkerJumpHarness, {
          onReady: (api) => {
            markerJump = api;
          },
          scrollRoot,
          sessionId: change === "session" ? "session-2" : "session-1",
          virtualizerHandle,
        }),
      );
      const mountedSlot = document.createElement("article");
      mountedSlot.dataset.sessionSearchItemKey = "message:shared-message";
      scrollRoot.append(mountedSlot);

      act(() => {
        frames.flushNextFrame();
      });

      expect(scrollIntoView).not.toHaveBeenCalled();
    } finally {
      frames.restore();
      HTMLElement.prototype.scrollIntoView = originalScrollIntoView;
    }
  });

  it("falls back to mounted slot lookup when the virtualizer cannot jump", () => {
    const frames = installManualAnimationFrames();
    const originalScrollIntoView = HTMLElement.prototype.scrollIntoView;
    const scrollIntoView = vi.fn();
    const scrollRoot = document.createElement("section");
    const markerSlot = document.createElement("article");
    const virtualizerHandle = makeVirtualizerHandle(vi.fn(() => false));
    let markerJump: MarkerJumpApi | null = null;
    markerSlot.dataset.sessionSearchItemKey = "message:message-1";
    scrollRoot.append(markerSlot);
    HTMLElement.prototype.scrollIntoView = function scrollIntoViewMock(
      this: HTMLElement,
      options?: ScrollIntoViewOptions,
    ) {
      scrollIntoView(this.dataset.sessionSearchItemKey, options);
    };

    try {
      render(
        createElement(MarkerJumpHarness, {
          onReady: (api) => {
            markerJump = api;
          },
          scrollRoot,
          sessionId: "session-1",
          virtualizerHandle,
        }),
      );

      act(() => {
        markerJump?.jumpToMarker(
          makeMarker("marker-1", { messageId: "message-1" }),
        );
      });

      expect(virtualizerHandle.jumpToMessageId).toHaveBeenCalledWith(
        "message-1",
        { align: "center", flush: true },
      );
      expect(scrollIntoView).toHaveBeenCalledTimes(1);
      expect(scrollIntoView).toHaveBeenCalledWith("message:message-1", {
        block: "center",
        behavior: "smooth",
      });
      expect(frames.callbacks.size).toBe(0);
    } finally {
      frames.restore();
      HTMLElement.prototype.scrollIntoView = originalScrollIntoView;
    }
  });

  it("does not schedule marker jump correction when the mounted slot is found synchronously", () => {
    const frames = installManualAnimationFrames();
    const originalScrollIntoView = HTMLElement.prototype.scrollIntoView;
    const scrollIntoView = vi.fn();
    const scrollRoot = document.createElement("section");
    const markerSlot = document.createElement("article");
    const virtualizerHandle = makeVirtualizerHandle();
    let markerJump: MarkerJumpApi | null = null;
    markerSlot.dataset.sessionSearchItemKey = "message:message-1";
    scrollRoot.append(markerSlot);
    HTMLElement.prototype.scrollIntoView = function scrollIntoViewMock(
      this: HTMLElement,
      options?: ScrollIntoViewOptions,
    ) {
      scrollIntoView(this.dataset.sessionSearchItemKey, options);
    };

    try {
      render(
        createElement(MarkerJumpHarness, {
          onReady: (api) => {
            markerJump = api;
          },
          scrollRoot,
          sessionId: "session-1",
          virtualizerHandle,
        }),
      );

      act(() => {
        markerJump?.jumpToMarker(
          makeMarker("marker-1", { messageId: "message-1" }),
        );
      });

      expect(virtualizerHandle.jumpToMessageId).toHaveBeenCalledWith(
        "message-1",
        { align: "center", flush: true },
      );
      expect(scrollIntoView).toHaveBeenCalledTimes(1);
      expect(scrollIntoView).toHaveBeenCalledWith("message:message-1", {
        block: "center",
        behavior: "auto",
      });
      expect(frames.callbacks.size).toBe(0);
    } finally {
      frames.restore();
      HTMLElement.prototype.scrollIntoView = originalScrollIntoView;
    }
  });

  it("requests bounded history pages until an off-window marker target becomes reachable", () => {
    const frames = installManualAnimationFrames();
    const scrollRoot = document.createElement("section");
    const jumpToMessageId = vi.fn((_messageId: string) => false);
    const virtualizerHandle = makeVirtualizerHandle(jumpToMessageId);
    const onMissingMessageJump = vi.fn(() => true);
    let markerJump: MarkerJumpApi | null = null;

    try {
      const { rerender } = render(
        createElement(MarkerJumpHarness, {
          historyWindowKey: "window-1",
          onMissingMessageJump,
          onReady: (api) => {
            markerJump = api;
          },
          scrollRoot,
          sessionId: "session-1",
          virtualizerHandle,
        }),
      );

      act(() => {
        markerJump?.jumpToMarker(
          makeMarker("marker-old", { messageId: "message-old" }),
        );
      });
      expect(onMissingMessageJump).toHaveBeenCalledTimes(1);

      rerender(
        createElement(MarkerJumpHarness, {
          historyWindowKey: "window-2",
          onMissingMessageJump,
          onReady: (api) => {
            markerJump = api;
          },
          scrollRoot,
          sessionId: "session-1",
          virtualizerHandle,
        }),
      );
      act(() => {
        frames.flushNextFrame();
        frames.flushNextFrame();
      });
      expect(onMissingMessageJump).toHaveBeenCalledTimes(2);

      jumpToMessageId.mockReturnValue(true);
      rerender(
        createElement(MarkerJumpHarness, {
          historyWindowKey: "window-3",
          onMissingMessageJump,
          onReady: (api) => {
            markerJump = api;
          },
          scrollRoot,
          sessionId: "session-1",
          virtualizerHandle,
        }),
      );
      act(() => {
        frames.flushNextFrame();
      });

      expect(jumpToMessageId).toHaveBeenLastCalledWith("message-old", {
        align: "center",
        flush: true,
      });
      expect(onMissingMessageJump).toHaveBeenCalledTimes(2);
    } finally {
      frames.restore();
    }
  });

  it.each([
    { label: "newer", position: 9_400 },
    { label: "older", position: 120 },
  ])(
    "uses one centered page to reach a $label non-resident marker",
    async ({ position }) => {
      const frames = installManualAnimationFrames();
      const jumpToMessageId = vi.fn((_messageId: string) => false);
      const virtualizerHandle = makeVirtualizerHandle(jumpToMessageId);
      const requestMarkerHistoryAround = vi.fn(async () => {
        jumpToMessageId.mockReturnValue(true);
        return true;
      });
      let markerJump: MarkerJumpApi | null = null;
      try {
        render(
          createElement(MarkerJumpHarness, {
            onReady: (api) => {
              markerJump = api;
            },
            requestMarkerHistoryAround,
            scrollRoot: document.createElement("section"),
            sessionId: "session-1",
            virtualizerHandle,
          }),
        );

        await act(async () => {
          markerJump?.jumpToMarker(
            makeMarker("marker-centered", {
              messageId: "message-centered",
              messageIndexHint: position,
            }),
          );
          await Promise.resolve();
        });
        act(() => frames.flushNextFrame());

        expect(requestMarkerHistoryAround).toHaveBeenCalledOnce();
        expect(requestMarkerHistoryAround).toHaveBeenCalledWith(position);
        expect(jumpToMessageId).toHaveBeenLastCalledWith(
          "message-centered",
          { align: "center", flush: true },
        );
      } finally {
        frames.restore();
      }
    },
  );

  it.each([
    { direction: "older", failure: "rejected", position: 120 },
    { direction: "newer", failure: "rejected", position: 900 },
    { direction: "older", failure: "not applied", position: 120 },
    { direction: "newer", failure: "not applied", position: 900 },
    { direction: "older", failure: "exhausted retries", position: 120 },
    { direction: "newer", failure: "exhausted retries", position: 900 },
  ])(
    "recovers a $direction marker exactly once after centered history is $failure",
    async ({ direction, failure, position }) => {
      const frames = installManualAnimationFrames();
      const jumpToMessageId = vi.fn((_messageId: string) => false);
      const virtualizerHandle = makeVirtualizerHandle(jumpToMessageId);
      const onMissingMessageJump = vi.fn(() => true);
      const requestMarkerHistoryAround = vi.fn(async () => {
        if (failure === "rejected") {
          throw new Error("centered history failed");
        }
        return failure !== "not applied";
      });
      let markerJump: MarkerJumpApi | null = null;
      const clickMarker = async () => {
        await act(async () => {
          markerJump?.jumpToMarker(
            makeMarker("marker-terminal", {
              messageId: "message-terminal",
              messageIndexHint: position,
            }),
          );
          await Promise.resolve();
        });
        if (failure === "exhausted retries") {
          act(() => {
            frames.flushNextFrame();
            frames.flushNextFrame();
          });
        }
      };

      try {
        render(
          createElement(MarkerJumpHarness, {
            messageStartIndex: 500,
            onMissingMessageJump,
            onReady: (api) => {
              markerJump = api;
            },
            requestMarkerHistoryAround,
            scrollRoot: document.createElement("section"),
            sessionId: "session-1",
            virtualizerHandle,
          }),
        );

        await clickMarker();

        expect(requestMarkerHistoryAround).toHaveBeenCalledOnce();
        expect(onMissingMessageJump).toHaveBeenCalledTimes(
          direction === "older" ? 1 : 0,
        );
        expect(frames.callbacks.size).toBe(0);

        await clickMarker();

        expect(requestMarkerHistoryAround).toHaveBeenCalledTimes(2);
        expect(onMissingMessageJump).toHaveBeenCalledTimes(
          direction === "older" ? 2 : 0,
        );
        expect(frames.callbacks.size).toBe(0);
      } finally {
        frames.restore();
      }
    },
  );

  it("does not recover a rejected marker jump after newer user scroll input", async () => {
    const frames = installManualAnimationFrames();
    const deferred = createDeferred<boolean>();
    const jumpToMessageId = vi.fn((_messageId: string) => false);
    const virtualizerHandle = makeVirtualizerHandle(jumpToMessageId);
    const onMissingMessageJump = vi.fn(() => true);
    const requestMarkerHistoryAround = vi.fn(() => deferred.promise);
    let markerJump: MarkerJumpApi | null = null;
    try {
      render(
        createElement(MarkerJumpHarness, {
          messageStartIndex: 500,
          onMissingMessageJump,
          onReady: (api) => {
            markerJump = api;
          },
          requestMarkerHistoryAround,
          scrollRoot: document.createElement("section"),
          sessionId: "session-1",
          virtualizerHandle,
        }),
      );
      act(() =>
        markerJump?.jumpToMarker(
          makeMarker("marker-stale-failure", {
            messageId: "message-stale-failure",
            messageIndexHint: 120,
          }),
        ),
      );

      virtualizerHandle.beginUserScrollNavigation();
      await act(async () => {
        deferred.reject(new Error("centered history failed"));
        await deferred.promise.catch(() => undefined);
      });

      expect(onMissingMessageJump).not.toHaveBeenCalled();
      expect(frames.callbacks.size).toBe(0);
    } finally {
      frames.restore();
    }
  });

  it.each([
    "marker", "scroll before adoption", "scroll before retry",
  ])("drops stale page retries after %s", async (action) => {
    const frames = installManualAnimationFrames();
    const jumpToMessageId = vi.fn((_messageId: string) => false);
    const virtualizerHandle = makeVirtualizerHandle(jumpToMessageId);
    const onMissingMessageJump = vi.fn(() => true);
    const requestMarkerHistoryAround = vi.fn(async () => false);
    const scrollRoot = document.createElement("section");
    let markerJump: MarkerJumpApi | null = null;
    try {
      const { rerender } = render(
        createElement(MarkerJumpHarness, {
          historyWindowKey: "window-1",
          messageStartIndex: 500,
          onMissingMessageJump,
          onReady: (api) => {
            markerJump = api;
          },
          requestMarkerHistoryAround,
          scrollRoot,
          sessionId: "session-1",
          virtualizerHandle,
        }),
      );
      await act(async () => {
        markerJump?.jumpToMarker(
          makeMarker("marker-older", {
            messageId: "message-older",
            messageIndexHint: 120,
          }),
        );
        await Promise.resolve();
      });
      expect(onMissingMessageJump).toHaveBeenCalledOnce();

      if (action === "marker") {
        const residentSlot = document.createElement("article");
        residentSlot.dataset.sessionSearchItemKey = "message:message-resident";
        scrollRoot.append(residentSlot);
        jumpToMessageId.mockReturnValue(true);
        act(() => markerJump?.jumpToMarker(makeMarker("marker-resident", {
          messageId: "message-resident", messageIndexHint: 520,
        })));
      } else if (action === "scroll before adoption") {
        virtualizerHandle.beginUserScrollNavigation();
        jumpToMessageId.mockReturnValue(true);
      }
      rerender(
        createElement(MarkerJumpHarness, {
          historyWindowKey: "window-2",
          messageStartIndex: 500,
          onMissingMessageJump,
          onReady: (api) => {
            markerJump = api;
          },
          requestMarkerHistoryAround,
          scrollRoot,
          sessionId: "session-1",
          virtualizerHandle,
        }),
      );

      if (action === "scroll before retry") {
        act(() => frames.flushNextFrame());
        virtualizerHandle.beginUserScrollNavigation();
      }
      if (frames.callbacks.size) act(() => frames.flushNextFrame());
      expect.soft(jumpToMessageId).toHaveBeenCalledTimes(action === "scroll before adoption" ? 1 : 2);
      expect(onMissingMessageJump).toHaveBeenCalledOnce();
      expect(frames.callbacks.size).toBe(0);
    } finally {
      frames.restore();
    }
  });

  it("cancels the adopted marker retry after newer user scroll input", async () => {
    const frames = installManualAnimationFrames();
    const deferred = createDeferred<boolean>();
    const jumpToMessageId = vi.fn((_messageId: string) => false);
    const virtualizerHandle = makeVirtualizerHandle(jumpToMessageId);
    const requestMarkerHistoryAround = vi.fn(() => deferred.promise);
    let markerJump: MarkerJumpApi | null = null;
    try {
      render(
        createElement(MarkerJumpHarness, {
          onReady: (api) => {
            markerJump = api;
          },
          requestMarkerHistoryAround,
          scrollRoot: document.createElement("section"),
          sessionId: "session-1",
          virtualizerHandle,
        }),
      );
      act(() =>
        markerJump?.jumpToMarker(
          makeMarker("marker-late", {
            messageId: "message-late",
            messageIndexHint: 500,
          }),
        ),
      );
      expect(virtualizerHandle.beginUserScrollNavigation).toHaveBeenCalledOnce();

      // Models a wheel/PageUp/thumb event advancing the shared arbiter while
      // the around-page request is in flight.
      virtualizerHandle.beginUserScrollNavigation();
      await act(async () => {
        deferred.resolve(true);
        await deferred.promise;
      });

      expect(jumpToMessageId).toHaveBeenCalledTimes(1);
      expect(frames.callbacks.size).toBe(0);
    } finally {
      frames.restore();
    }
  });

  it("cancels an in-flight centered marker jump when the session changes", async () => {
    const frames = installManualAnimationFrames();
    const deferred = createDeferred<boolean>();
    const jumpToMessageId = vi.fn((_messageId: string) => false);
    const virtualizerHandle = makeVirtualizerHandle(jumpToMessageId);
    const requestMarkerHistoryAround = vi.fn(() => deferred.promise);
    let markerJump: MarkerJumpApi | null = null;
    try {
      const { rerender } = render(
        createElement(MarkerJumpHarness, {
          onReady: (api) => {
            markerJump = api;
          },
          requestMarkerHistoryAround,
          scrollRoot: document.createElement("section"),
          sessionId: "session-1",
          virtualizerHandle,
        }),
      );
      act(() =>
        markerJump?.jumpToMarker(
          makeMarker("marker-old-session", {
            messageId: "message-old-session",
            messageIndexHint: 700,
          }),
        ),
      );
      rerender(
        createElement(MarkerJumpHarness, {
          onReady: (api) => {
            markerJump = api;
          },
          requestMarkerHistoryAround,
          scrollRoot: document.createElement("section"),
          sessionId: "session-2",
          virtualizerHandle,
        }),
      );
      await act(async () => {
        deferred.resolve(true);
        await deferred.promise;
      });

      expect(jumpToMessageId).toHaveBeenCalledTimes(1);
      expect(frames.callbacks.size).toBe(0);
    } finally {
      frames.restore();
    }
  });

  it("stops after one centered request when the hinted target stays absent", async () => {
    const frames = installManualAnimationFrames();
    const jumpToMessageId = vi.fn((_messageId: string) => false);
    const virtualizerHandle = makeVirtualizerHandle(jumpToMessageId);
    const requestMarkerHistoryAround = vi.fn(async () => true);
    let markerJump: MarkerJumpApi | null = null;
    try {
      render(
        createElement(MarkerJumpHarness, {
          onReady: (api) => {
            markerJump = api;
          },
          requestMarkerHistoryAround,
          scrollRoot: document.createElement("section"),
          sessionId: "session-1",
          virtualizerHandle,
        }),
      );
      await act(async () => {
        markerJump?.jumpToMarker(
          makeMarker("marker-stale-hint", {
            messageId: "message-not-in-page",
            messageIndexHint: 800,
          }),
        );
        await Promise.resolve();
      });
      act(() => {
        frames.flushNextFrame();
        frames.flushNextFrame();
      });

      expect(requestMarkerHistoryAround).toHaveBeenCalledOnce();
      expect(jumpToMessageId).toHaveBeenCalledTimes(3);
      expect(frames.callbacks.size).toBe(0);
    } finally {
      frames.restore();
    }
  });

  it("lets a marker re-click supersede an older in-flight jump", async () => {
    const frames = installManualAnimationFrames();
    const firstRequest = createDeferred<boolean>();
    const secondRequest = createDeferred<boolean>();
    const jumpToMessageId = vi.fn((_messageId: string) => false);
    const virtualizerHandle = makeVirtualizerHandle(jumpToMessageId);
    const requestMarkerHistoryAround = vi
      .fn()
      .mockImplementationOnce(() => firstRequest.promise)
      .mockImplementationOnce(() => secondRequest.promise);
    let markerJump: MarkerJumpApi | null = null;
    try {
      render(
        createElement(MarkerJumpHarness, {
          onReady: (api) => {
            markerJump = api;
          },
          requestMarkerHistoryAround,
          scrollRoot: document.createElement("section"),
          sessionId: "session-1",
          virtualizerHandle,
        }),
      );
      act(() => {
        markerJump?.jumpToMarker(
          makeMarker("marker-first", {
            messageId: "message-first",
            messageIndexHint: 100,
          }),
        );
        markerJump?.jumpToMarker(
          makeMarker("marker-second", {
            messageId: "message-second",
            messageIndexHint: 900,
          }),
        );
      });
      jumpToMessageId.mockImplementation((messageId: string) =>
        messageId === "message-second",
      );
      await act(async () => {
        firstRequest.resolve(true);
        secondRequest.resolve(true);
        await Promise.all([firstRequest.promise, secondRequest.promise]);
      });
      act(() => frames.flushNextFrame());

      expect(requestMarkerHistoryAround).toHaveBeenCalledTimes(2);
      expect(jumpToMessageId).toHaveBeenCalledWith("message-first", {
        align: "center",
        flush: true,
      });
      expect(jumpToMessageId).toHaveBeenLastCalledWith("message-second", {
        align: "center",
        flush: true,
      });
      expect(
        jumpToMessageId.mock.calls.filter(([messageId]) =>
          messageId === "message-first",
        ),
      ).toHaveLength(1);
    } finally {
      frames.restore();
    }
  });

  it.each([
    "url(https://example.test/marker)",
    "var(--signal-blue)",
    "linear-gradient(red, blue)",
  ])("normalizes chip color %s before assigning CSS custom properties", (color) => {
    const marker = makeMarker("marker-1", {
      color,
    });
    const { container } = render(
      createElement(ConversationMarkerFloatingWindow, {
        markers: [marker],
        activeMarkerId: null,
        onClose: vi.fn(),
        onJump: vi.fn(),
        onNavigatePrevious: vi.fn(),
        onNavigateNext: vi.fn(),
      }),
    );

    const chip = container.querySelector<HTMLElement>(
      ".conversation-marker-chip",
    );

    expect(chip).not.toBeNull();
    expect(chip?.style.getPropertyValue("--conversation-marker-color")).toBe(
      DEFAULT_CONVERSATION_MARKER_COLOR,
    );
  });

  it("keeps the three named header controls keyboard operable", async () => {
    const user = userEvent.setup();
    const onClose = vi.fn();
    const onNavigatePrevious = vi.fn();
    const onNavigateNext = vi.fn();
    render(createElement(ConversationMarkerFloatingWindow, {
      markers: [makeMarker("marker-1")],
      activeMarkerId: null,
      onClose,
      onJump: vi.fn(),
      onNavigatePrevious,
      onNavigateNext,
    }));
    const names = ["Previous marker", "Next marker", "Hide markers window"];
    for (const name of names) {
      const button = screen.getByRole("button", { name });
      expect(button).toHaveAttribute("title", name);
      expect(button.querySelector("svg")).toHaveAttribute("aria-hidden", "true");
    }
    screen.getByRole("button", { name: names[0] }).focus();
    await user.keyboard("{Enter}");
    await user.tab();
    expect(screen.getByRole("button", { name: names[1] })).toHaveFocus();
    await user.keyboard(" ");
    await user.tab();
    expect(screen.getByRole("button", { name: names[2] })).toHaveFocus();
    await user.keyboard("{Enter}");
    expect(onNavigatePrevious).toHaveBeenCalledTimes(1);
    expect(onNavigateNext).toHaveBeenCalledTimes(1);
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("renders the floating-window close affordance as an icon-only button", () => {
    render(
      createElement(ConversationMarkerFloatingWindow, {
        markers: [],
        activeMarkerId: null,
        onClose: vi.fn(),
        onJump: vi.fn(),
        onNavigatePrevious: vi.fn(),
        onNavigateNext: vi.fn(),
      }),
    );

    const closeButton = screen.getByRole("button", {
      name: "Hide markers window",
    });

    expect(closeButton).not.toHaveTextContent("x");
    expect(closeButton.querySelector("svg")).not.toBeNull();
  });
});
