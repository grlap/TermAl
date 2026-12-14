// Deterministic pagination, operation-count, retry, abort and generation-reset
// tests for useWorkList. No wall-clock timings, timers, polling, or live store calls.
import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ApiRequestError } from "../api-request";
import { readProjectWork, type WorkItem, type WorkListResponse } from "../work-visualizer-api";
import { useWorkList } from "./use-work-list";

vi.mock("../work-visualizer-api", () => ({ readProjectWork: vi.fn() }));

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function makeItem(idValue: string, onIdRead?: () => void): WorkItem {
  const item: WorkItem = {
    id: idValue,
    shortRef: idValue,
    title: `Task ${idValue}`,
    kind: "task",
    lifecycle: "open",
    availability: "ready",
    priority: 2,
    labels: ["topic"],
    assignedTo: null,
    parentId: null,
    updatedAt: "today",
    blockedBy: [],
    source: "engram",
    prerequisites: [],
  };
  if (onIdRead) {
    Object.defineProperty(item, "id", {
      enumerable: true,
      configurable: true,
      get() {
        onIdRead();
        return idValue;
      },
    });
  }
  return item;
}

function makePage(
  items: WorkItem[],
  {
    shownBefore = 0,
    total = items.length,
    after = null,
    more = after !== null,
    readerId = "reader",
  }: {
    shownBefore?: number;
    total?: number;
    after?: string | null;
    more?: boolean;
    readerId?: string;
  } = {},
): WorkListResponse {
  return {
    readerId,
    observedAt: "now",
    sources: [{ source: "engram", state: "ready", message: "Open work" }],
    page: { items, total, shownBefore, more, after, hint: null },
  };
}

describe("useWorkList generation-scoped deduplication", () => {
  beforeEach(() => {
    vi.resetAllMocks();
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("checks each continuation page without re-reading previously loaded item IDs", async () => {
    const pageCount = 5;
    const pageSize = 10;
    const total = pageCount * pageSize;
    const idReadsByPage = Array.from({ length: pageCount }, () => 0);
    const replies = Array.from({ length: pageCount }, () => deferred<WorkListResponse>());

    vi.mocked(readProjectWork).mockImplementation((_project, _filters, _signal, continuation) => {
      const pageIndex = continuation ? Number(continuation.after.slice(1)) / pageSize : 0;
      return replies[pageIndex].promise;
    });

    const { result } = renderHook(() => useWorkList("project"));
    expect(readProjectWork).toHaveBeenCalledTimes(1);

    // Resolve page 0 first and verify initial load.
    const page0Items = Array.from({ length: pageSize }, (_, i) =>
      makeItem(`item-${i}`, () => { idReadsByPage[0] += 1; }),
    );
    await act(async () => {
      replies[0].resolve(makePage(page0Items, { shownBefore: 0, total, after: `c${pageSize}`, more: true }));
    });
    expect(result.current.result?.page?.items).toHaveLength(pageSize);

    // Track reads of previously committed pages while continuation pages load.
    const readsAfterCommit = [...idReadsByPage];
    let priorPageReadsDuringContinuations = 0;

    for (let pageIndex = 1; pageIndex < pageCount; pageIndex += 1) {
      const start = pageIndex * pageSize;
      const isLast = pageIndex === pageCount - 1;
      const pageItems = Array.from({ length: pageSize }, (_, i) =>
        makeItem(`item-${start + i}`, () => { idReadsByPage[pageIndex] += 1; }),
      );
      expect(readProjectWork).toHaveBeenCalledTimes(pageIndex + 1);
      await act(async () => {
        replies[pageIndex].resolve(
          makePage(pageItems, {
            shownBefore: start,
            total,
            after: isLast ? null : `c${start + pageSize}`,
            more: !isLast,
          }),
        );
      });
      expect(result.current.result?.page?.items).toHaveLength(start + pageSize);

      for (let prior = 0; prior < pageIndex; prior += 1) {
        priorPageReadsDuringContinuations += idReadsByPage[prior] - readsAfterCommit[prior];
        readsAfterCommit[prior] = idReadsByPage[prior];
      }
      readsAfterCommit[pageIndex] = idReadsByPage[pageIndex];
    }

    expect(result.current.error).toBeNull();
    expect(result.current.needsReload).toBe(false);
    expect(result.current.result?.page?.items).toHaveLength(total);
    // Previously loaded rows must never be rescanned on subsequent pages.
    expect(priorPageReadsDuringContinuations).toBe(0);
    // Incoming rows are read at most twice per item (overlap check + Set commit).
    for (let pageIndex = 1; pageIndex < pageCount; pageIndex += 1) {
      expect(idReadsByPage[pageIndex]).toBeLessThanOrEqual(pageSize * 2);
    }
    expect(readProjectWork).toHaveBeenCalledTimes(pageCount);
  });

  it("detects an overlap on the last page against page 0 without rescanning prior items and requires reload", async () => {
    const pageCount = 5;
    const pageSize = 10;
    const total = pageCount * pageSize;
    let page0Reads = 0;
    const replies = Array.from({ length: pageCount }, () => deferred<WorkListResponse>());

    vi.mocked(readProjectWork).mockImplementation((_project, _filters, _signal, continuation) => {
      const pageIndex = continuation ? Number(continuation.after.slice(1)) / pageSize : 0;
      return replies[pageIndex].promise;
    });

    const { result } = renderHook(() => useWorkList("project"));
    expect(readProjectWork).toHaveBeenCalledTimes(1);

    const page0Items = Array.from({ length: pageSize }, (_, i) =>
      makeItem(`item-${i}`, () => { page0Reads += 1; }),
    );
    await act(async () => {
      replies[0].resolve(makePage(page0Items, { shownBefore: 0, total, after: `c${pageSize}`, more: true }));
    });
    expect(result.current.result?.page?.items).toHaveLength(pageSize);
    const page0ReadsAfterFirst = page0Reads;

    for (let pageIndex = 1; pageIndex < pageCount - 1; pageIndex += 1) {
      const start = pageIndex * pageSize;
      const pageItems = Array.from({ length: pageSize }, (_, i) => makeItem(`item-${start + i}`));
      expect(readProjectWork).toHaveBeenCalledTimes(pageIndex + 1);
      await act(async () => {
        replies[pageIndex].resolve(
          makePage(pageItems, { shownBefore: start, total, after: `c${start + pageSize}`, more: true }),
        );
      });
      expect(result.current.result?.page?.items).toHaveLength(start + pageSize);
    }

    // Last page overlaps the very first item from page 0.
    const lastStart = (pageCount - 1) * pageSize;
    const lastItems = Array.from({ length: pageSize }, (_, i) =>
      makeItem(i === pageSize - 1 ? "item-0" : `item-${lastStart + i}`),
    );
    expect(readProjectWork).toHaveBeenCalledTimes(pageCount);
    await act(async () => {
      replies[pageCount - 1].resolve(
        makePage(lastItems, { shownBefore: lastStart, total, after: null, more: false }),
      );
    });

    expect(result.current.needsReload).toBe(true);
    expect(result.current.error).toBe("Work page generation changed. Refresh to read a fresh list.");
    expect(result.current.result?.page).toBeNull();
    expect(result.current.result?.readerId).toBeNull();
    expect(result.current.result?.sources[0]?.state).toBe("error");
    expect(page0Reads).toBe(page0ReadsAfterFirst);

    // Retry is blocked while reload is required.
    act(() => { result.current.retry(); });
    expect(readProjectWork).toHaveBeenCalledTimes(pageCount);

    // Reload starts a fresh generation and accepts previously seen item-0 on a valid continuation.
    const freshFirst = deferred<WorkListResponse>();
    const freshSecond = deferred<WorkListResponse>();
    vi.mocked(readProjectWork)
      .mockReturnValueOnce(freshFirst.promise)
      .mockReturnValueOnce(freshSecond.promise);
    act(() => { result.current.reload(); });
    expect(readProjectWork).toHaveBeenCalledTimes(pageCount + 1);
    await act(async () => {
      freshFirst.resolve(makePage([makeItem("fresh-0")], { shownBefore: 0, total: 2, after: "f1", more: true }));
    });
    expect(readProjectWork).toHaveBeenCalledTimes(pageCount + 2);
    await act(async () => {
      freshSecond.resolve(makePage([makeItem("item-0")], { shownBefore: 1, total: 2, after: null, more: false }));
    });
    expect(result.current.result?.page?.items.map(item => item.id)).toEqual(["fresh-0", "item-0"]);
    expect(result.current.error).toBeNull();
    expect(result.current.needsReload).toBe(false);
  });

  it("does not commit IDs from a rejected no-progress page and preserves prior IDs across Retry on the same cursor", async () => {
    const first = deferred<WorkListResponse>();
    const noProgress = deferred<WorkListResponse>();
    const retriedSecond = deferred<WorkListResponse>();
    const thirdError = deferred<WorkListResponse>();
    const thirdOverlap = deferred<WorkListResponse>();

    vi.mocked(readProjectWork)
      .mockReturnValueOnce(first.promise)
      .mockReturnValueOnce(noProgress.promise)
      .mockReturnValueOnce(retriedSecond.promise)
      .mockReturnValueOnce(thirdError.promise)
      .mockReturnValueOnce(thirdOverlap.promise);

    const { result } = renderHook(() => useWorkList("project"));
    expect(readProjectWork).toHaveBeenCalledTimes(1);

    await act(async () => {
      first.resolve(makePage([makeItem("item-0"), makeItem("item-1")], {
        shownBefore: 0, total: 6, after: "c2", more: true,
      }));
    });
    expect(readProjectWork).toHaveBeenCalledTimes(2);

    // Page 1 returns new IDs but repeats the old cursor -> no progress.
    await act(async () => {
      noProgress.resolve(makePage([makeItem("item-2"), makeItem("item-3")], {
        shownBefore: 2, total: 6, after: "c2", more: true,
      }));
    });
    expect(result.current.error).toBe("Work page made no progress. Retry this page or refresh the list.");
    expect(result.current.needsReload).toBe(false);
    expect(result.current.result?.page?.items.map(item => item.id)).toEqual(["item-0", "item-1"]);

    // Retry the same cursor with valid advancing cursor; item-2/item-3 must NOT be rejected as duplicates.
    act(() => { result.current.retry(); });
    expect(readProjectWork).toHaveBeenCalledTimes(3);
    expect(vi.mocked(readProjectWork).mock.calls[2][3]).toEqual({ after: "c2", readerId: "reader" });
    await act(async () => {
      retriedSecond.resolve(makePage([makeItem("item-2"), makeItem("item-3")], {
        shownBefore: 2, total: 6, after: "c4", more: true,
      }));
    });
    expect(result.current.result?.page?.items).toHaveLength(4);
    expect(result.current.error).toBeNull();

    // Transient failure on page 2 keeps partial list and pauses until Retry.
    expect(readProjectWork).toHaveBeenCalledTimes(4);
    await act(async () => { thirdError.reject(new Error("Offline")); });
    expect(result.current.error).toBe("Offline");
    expect(result.current.needsReload).toBe(false);
    expect(result.current.result?.page?.items).toHaveLength(4);

    // Retry page 2 on same cursor; overlap with page 0 is still caught.
    act(() => { result.current.retry(); });
    expect(readProjectWork).toHaveBeenCalledTimes(5);
    expect(vi.mocked(readProjectWork).mock.calls[4][3]).toEqual({ after: "c4", readerId: "reader" });
    await act(async () => {
      thirdOverlap.resolve(makePage([makeItem("item-4"), makeItem("item-0")], {
        shownBefore: 4, total: 6, after: null, more: false,
      }));
    });
    expect(result.current.needsReload).toBe(true);
    expect(result.current.error).toBe("Work page generation changed. Refresh to read a fresh list.");
  });

  it("resets seen IDs cleanly on search and project changes and ignores late aborted continuations", async () => {
    const gen1First = deferred<WorkListResponse>();
    const gen1Second = deferred<WorkListResponse>();
    const gen2First = deferred<WorkListResponse>();
    const gen2Second = deferred<WorkListResponse>();
    const gen3First = deferred<WorkListResponse>();
    const gen3Second = deferred<WorkListResponse>();

    vi.mocked(readProjectWork)
      .mockReturnValueOnce(gen1First.promise)
      .mockReturnValueOnce(gen1Second.promise)
      .mockReturnValueOnce(gen2First.promise)
      .mockReturnValueOnce(gen2Second.promise)
      .mockReturnValueOnce(gen3First.promise)
      .mockReturnValueOnce(gen3Second.promise);

    const { result, rerender } = renderHook(
      ({ projectId, search }) => useWorkList(projectId, search),
      { initialProps: { projectId: "project-a", search: "" } },
    );
    expect(readProjectWork).toHaveBeenCalledTimes(1);

    await act(async () => {
      gen1First.resolve(makePage([makeItem("shared-0"), makeItem("shared-1")], {
        shownBefore: 0, total: 4, after: "c2", more: true,
      }));
    });
    expect(readProjectWork).toHaveBeenCalledTimes(2);
    const gen1Signal = vi.mocked(readProjectWork).mock.calls[1][2];

    // Switch search -> aborts gen 1 and resets seen IDs.
    rerender({ projectId: "project-a", search: "alpha" });
    expect(gen1Signal.aborted).toBe(true);
    expect(readProjectWork).toHaveBeenCalledTimes(3);

    // Late response from aborted gen 1 must not pollute gen 2's seen IDs.
    await act(async () => {
      gen1Second.resolve(makePage([makeItem("aborted-2"), makeItem("aborted-3")], {
        shownBefore: 2, total: 4, after: null, more: false,
      }));
    });

    // Gen 2 uses distinct first-page IDs and places a gen-1 accepted ID and
    // an aborted gen-1 ID on its continuation so a leaked Set fails visibly.
    await act(async () => {
      gen2First.resolve(makePage([makeItem("search-0"), makeItem("search-1")], {
        shownBefore: 0, total: 4, after: "s2", more: true,
      }));
    });
    expect(readProjectWork).toHaveBeenCalledTimes(4);
    await act(async () => {
      gen2Second.resolve(makePage([makeItem("shared-0"), makeItem("aborted-2")], {
        shownBefore: 2, total: 4, after: null, more: false,
      }));
    });
    expect(result.current.result?.page?.items.map(item => item.id)).toEqual([
      "search-0", "search-1", "shared-0", "aborted-2",
    ]);
    expect(result.current.error).toBeNull();
    expect(result.current.needsReload).toBe(false);

    // Switch project -> resets seen IDs again and accepts previously seen IDs on a continuation.
    rerender({ projectId: "project-b", search: "alpha" });
    expect(readProjectWork).toHaveBeenCalledTimes(5);
    await act(async () => {
      gen3First.resolve(makePage([makeItem("proj-0")], {
        shownBefore: 0, total: 2, after: "p1", more: true,
      }));
    });
    expect(readProjectWork).toHaveBeenCalledTimes(6);
    await act(async () => {
      gen3Second.resolve(makePage([makeItem("shared-0")], {
        shownBefore: 1, total: 2, after: null, more: false,
      }));
    });
    expect(result.current.result?.page?.items.map(item => item.id)).toEqual(["proj-0", "shared-0"]);
    expect(result.current.error).toBeNull();
    expect(result.current.needsReload).toBe(false);
  });

  it("clears the generation and marks needsReload on 409 cursor conflict", async () => {
    const first = deferred<WorkListResponse>();
    const conflict = deferred<WorkListResponse>();

    vi.mocked(readProjectWork)
      .mockReturnValueOnce(first.promise)
      .mockReturnValueOnce(conflict.promise);

    const { result } = renderHook(() => useWorkList("project"));
    expect(readProjectWork).toHaveBeenCalledTimes(1);

    await act(async () => {
      first.resolve(makePage([makeItem("item-0")], { shownBefore: 0, total: 2, after: "c1", more: true }));
    });
    expect(readProjectWork).toHaveBeenCalledTimes(2);

    await act(async () => {
      conflict.reject(new ApiRequestError("request-failed", "work_catalog_cursor_invalid", { status: 409 }));
    });
    expect(result.current.needsReload).toBe(true);
    expect(result.current.result?.page).toBeNull();
    expect(result.current.result?.readerId).toBeNull();
    expect(result.current.error).toContain("Work list changed. Reload the list to continue.");
  });

  it("retries a failed first page cleanly and detects overlaps on its continuation", async () => {
    const firstFailure = deferred<WorkListResponse>();
    const retriedFirst = deferred<WorkListResponse>();
    const secondOverlap = deferred<WorkListResponse>();

    vi.mocked(readProjectWork)
      .mockReturnValueOnce(firstFailure.promise)
      .mockReturnValueOnce(retriedFirst.promise)
      .mockReturnValueOnce(secondOverlap.promise);

    const { result } = renderHook(() => useWorkList("project"));
    expect(readProjectWork).toHaveBeenCalledTimes(1);

    await act(async () => {
      firstFailure.reject(new Error("Temporary error"));
    });
    expect(result.current.error).toBe("Temporary error");
    expect(result.current.needsReload).toBe(false);

    act(() => { result.current.retry(); });
    expect(readProjectWork).toHaveBeenCalledTimes(2);

    await act(async () => {
      retriedFirst.resolve(makePage([makeItem("item-0")], { shownBefore: 0, total: 2, after: "c1", more: true }));
    });
    expect(readProjectWork).toHaveBeenCalledTimes(3);

    await act(async () => {
      secondOverlap.resolve(makePage([makeItem("item-0")], { shownBefore: 1, total: 2, after: null, more: false }));
    });
    expect(result.current.needsReload).toBe(true);
    expect(result.current.error).toBe("Work page generation changed. Refresh to read a fresh list.");
    expect(readProjectWork).toHaveBeenCalledTimes(3);
  });
});
