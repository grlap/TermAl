// Registered-wait projection and pane/board visibility, not launcher liveness.
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { makeTestRun, makeTestRunWait } from "./test-runs-fixtures";
import { applyTestRunWaitDelta } from "./test-run-waits";
import { TestRunsProvider } from "./test-runs-context";
import {
  TestRunWaitFailureNotice,
  TestRunWaitsContext,
  useHasPendingTestRunWait,
} from "./test-run-waits-context";
import { useContext } from "react";
import { SessionActivityStrip } from "./panels/session-activity-cards";
import { isSessionDeltaEvent } from "./app-live-state-delta-events";
import * as runsApi from "./test-runs-api";
import {
  SessionWaitIndicator,
  SessionWaitsContext,
  useHasPendingSessionWait,
} from "./session-waits-context";
import type { SessionWaitView } from "./session-waits";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

function makeWaitView(overrides: Partial<SessionWaitView> = {}): SessionWaitView {
  return {
    waitId: "wait-one",
    kind: "testRuns",
    sessionId: "session-owner",
    mode: "all",
    title: "Focused check",
    createdAt: "2026-09-25T12:00:00Z",
    registration: "pending",
    members: [
      {
        id: "test-one",
        origin: { kind: "local" },
        condition: "outstanding",
        reason: "running",
        verdict: "none",
        evidence: "pending",
        awaitingRecord: false,
      },
    ],
    satisfiedCount: 0,
    attentionCount: 0,
    totalCount: 1,
    delivery: "awaitingCondition",
    ...overrides,
  };
}

it("renders host-projected wait status without HTTP run reads or polling timers", () => {
  const readSpy = vi.spyOn(runsApi, "readTestRun");
  const intervalSpy = vi.spyOn(globalThis, "setInterval");
  const wait = makeWaitView({
    members: [
      {
        id: "test-one",
        origin: { kind: "local" },
        condition: "unknown",
        reason: "noPid",
        verdict: "unknown",
        evidence: "unknown",
        awaitingRecord: false,
      },
    ],
  });
  const rendered = render(
    <SessionWaitsContext.Provider value={{ [wait.sessionId]: [wait] }}>
      <SessionActivityStrip session={{ id: wait.sessionId, agent: "Codex", status: "idle" }} />
      <SessionWaitIndicator sessionId={wait.sessionId} status="idle" />
    </SessionWaitsContext.Provider>,
  );
  expect(screen.getByRole("status")).toHaveTextContent("no pid");
  expect(rendered.container.querySelector(".test-run-wait-indicator")).toHaveTextContent("test-one");
  expect(readSpy).not.toHaveBeenCalled();
  expect(intervalSpy).not.toHaveBeenCalled();
});

it("uses wait identity, not run identity, and removes only the consumed wait", () => {
  const first = makeTestRunWait();
  const second = makeTestRunWait({ id: "wait-two" });
  const both = applyTestRunWaitDelta([first], {
    type: "testRunWaitCreated",
    serverInstanceId: "test-server",
    revision: 2,
    wait: second,
  });
  expect(both).toHaveLength(2);
  const consumed = {
    type: "testRunWaitConsumed" as const,
    serverInstanceId: "test-server",
    revision: 3,
    sessionId: first.sessionId,
    waitId: first.id,
    reason: "sessionStopped" as const,
  };
  expect(applyTestRunWaitDelta(both, consumed)).toEqual([second]);
  expect(isSessionDeltaEvent(consumed)).toBe(false);
  expect(
    isSessionDeltaEvent({
      type: "testRunWaitResumeDispatchFailed",
      revision: 4,
      sessionId: first.sessionId,
      error: "failed",
    }),
  ).toBe(false);
  expect(
    isSessionDeltaEvent({
      type: "sessionWaitsUpdated",
      revision: 5,
      serverInstanceId: "test-server",
      seq: 1,
      sessionId: first.sessionId,
      waits: [],
    }),
  ).toBe(false);
});

it("keeps consumers of an empty wait context stable across run updates", () => {
  let renders = 0;
  function Consumer() {
    useContext(TestRunWaitsContext);
    renders++;
    return null;
  }
  const child = <Consumer />;
  const rendered = render(
    <TestRunsProvider snapshotReady runs={[]} open={vi.fn()}>
      {child}
    </TestRunsProvider>,
  );
  rendered.rerender(
    <TestRunsProvider snapshotReady runs={[makeTestRun()]} waits={[]} open={vi.fn()}>
      {child}
    </TestRunsProvider>,
  );
  expect(renders).toBe(1);
});

it("tracks pending wait membership through both TestRunWaitsContext and SessionWaitsContext", () => {
  const wait = makeTestRunWait();
  const waitView = makeWaitView({ sessionId: wait.sessionId });
  const seen: Array<[boolean, boolean]> = [];
  function Consumer({ sessionId }: { sessionId: string }) {
    seen.push([useHasPendingTestRunWait(sessionId), useHasPendingSessionWait(sessionId)]);
    return null;
  }
  const child = <Consumer sessionId={wait.sessionId} />;
  const view = (pending: boolean) => (
    <SessionWaitsContext.Provider value={pending ? { [wait.sessionId]: [waitView] } : {}}>
      <TestRunsProvider snapshotReady runs={[makeTestRun()]} waits={pending ? [wait] : []} open={vi.fn()}>
        {child}
      </TestRunsProvider>
    </SessionWaitsContext.Provider>
  );
  const rendered = render(view(true));
  rendered.rerender(view(false));
  expect(seen).toEqual([
    [true, true],
    [false, false],
  ]);
});

it("keeps the failure notice session-scoped and explicitly dismissible", () => {
  const dismiss = vi.fn();
  const failure = {
    type: "testRunWaitResumeDispatchFailed" as const,
    revision: 4,
    sessionId: "owner",
    error: "resume unavailable",
  };
  const view = (runs = [makeTestRun()]) => (
    <TestRunsProvider snapshotReady runs={runs} failures={{ owner: failure }} dismissFailure={dismiss} open={vi.fn()}>
      <TestRunWaitFailureNotice sessionId="owner" />
      <TestRunWaitFailureNotice sessionId="other" />
    </TestRunsProvider>
  );
  const rendered = render(view());
  expect(screen.getAllByText("Test-run resume failed")).toHaveLength(1);
  fireEvent.click(screen.getByText("Test-run resume failed"));
  expect(screen.getByText("resume unavailable")).toBeInTheDocument();
  rendered.rerender(view([]));
  expect(screen.getByText("resume unavailable")).toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Dismiss test-run resume failure" }));
  expect(dismiss).toHaveBeenCalledWith("owner");
});

it("announces a failure from one surface only: the pane notice, not the board's", () => {
  const failure = {
    type: "testRunWaitResumeDispatchFailed" as const,
    revision: 4,
    sessionId: "owner",
    error: "resume unavailable",
  };
  render(
    <TestRunsProvider snapshotReady runs={[]} failures={{ owner: failure }} open={vi.fn()}>
      <TestRunWaitFailureNotice sessionId="owner" />
      <TestRunWaitFailureNotice sessionId="owner" announce={false} />
    </TestRunsProvider>,
  );
  expect(screen.getAllByText("Test-run resume failed")).toHaveLength(2);
  expect(screen.getAllByRole("status")).toHaveLength(1);
  expect(screen.getAllByTitle("resume unavailable")).toHaveLength(2);
});

it("shows pane and board waits only when idle and clears them without adding transcript content", () => {
  const wait = makeWaitView();
  const view = (status: "idle" | "active", pending = true) => (
    <SessionWaitsContext.Provider value={pending ? { [wait.sessionId]: [wait] } : {}}>
      <SessionActivityStrip session={{ id: wait.sessionId, agent: "Codex", status }} />
      <SessionWaitIndicator sessionId={wait.sessionId} status={status} />
    </SessionWaitsContext.Provider>
  );
  const rendered = render(view("idle"));
  expect(screen.getByRole("status")).toHaveTextContent("is waiting for test runs");
  expect(rendered.container.querySelector(".test-run-wait-indicator")).toHaveTextContent("test-one");
  expect(rendered.container.querySelector(".message-card")).toBeNull();
  rendered.rerender(view("active"));
  expect(screen.getByRole("status")).toHaveTextContent("is working");
  expect(rendered.container.querySelector(".test-run-wait-indicator")).toBeNull();
  rendered.rerender(view("idle", false));
  expect(screen.getByRole("status")).toHaveTextContent("is idle");
});
