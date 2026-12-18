// Unified W1 session wait read-model, watermark ordering, and single-renderer tests.
import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  SessionWaitsWatermark,
  applySessionWaitsDelta,
  describeSessionWaitActivity,
  formatSessionWaitsPrompt,
  type SessionWaitView,
  type SessionWaitsMap,
} from "./session-waits";
import { SessionWaitIndicator, SessionWaitsContext } from "./session-waits-context";
import { SessionActivityStrip } from "./panels/session-activity-cards";
import * as runsApi from "./test-runs-api";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

function makeDelegationWait(overrides: Partial<SessionWaitView> = {}): SessionWaitView {
  return {
    waitId: "delegation-wait-1",
    kind: "delegations",
    sessionId: "session-owner",
    hostId: "host-a",
    hostGeneration: 1,
    mode: "all",
    title: "Code review pair",
    createdAt: "2026-12-15T06:00:00Z",
    registration: "pending",
    members: [
      { id: "del-codex", origin: { kind: "local" }, condition: "satisfied", reason: "completed" },
      { id: "del-claude", origin: { kind: "local" }, condition: "needsAttention", reason: "held" },
      { id: "del-extra", origin: { kind: "local" }, condition: "outstanding", reason: "running" },
    ],
    satisfiedCount: 1,
    attentionCount: 1,
    totalCount: 3,
    delivery: "awaitingCondition",
    ...overrides,
  };
}

function makeTestRunWait(overrides: Partial<SessionWaitView> = {}): SessionWaitView {
  return {
    waitId: "test-run-wait-1",
    kind: "testRuns",
    sessionId: "session-owner",
    hostId: "host-a",
    hostGeneration: 1,
    mode: "all",
    title: "Focused check",
    createdAt: "2026-12-15T06:01:00Z",
    registration: "resumedAwaitingEvidence",
    members: [
      {
        id: "run-local-1",
        origin: { kind: "local" },
        condition: "satisfied",
        reason: "passed",
        verdict: "pass",
        evidence: "rejected",
        awaitingRecord: false,
      },
      {
        id: "run-local-2",
        origin: { kind: "local" },
        condition: "satisfied",
        reason: "passed",
        verdict: "pass",
        evidence: "pending",
        awaitingRecord: true,
      },
    ],
    satisfiedCount: 2,
    attentionCount: 0,
    totalCount: 2,
    delivery: "resumeQueuedStartUnknown",
    ...overrides,
  };
}

describe("SessionWaitsWatermark", () => {
  it("prevents an older snapshot at equal global revision from undoing a newer ACK delta", () => {
    const watermark = new SessionWaitsWatermark();
    const waitA = makeDelegationWait({ sessionId: "session-a" });
    const waitBOld = makeTestRunWait({ sessionId: "session-b", title: "Before ACK" });
    const waitBNew = makeTestRunWait({ sessionId: "session-b", title: "After ACK" });

    // Initial snapshot at seq 10 (global revision R)
    let state: SessionWaitsMap = {};
    let res = watermark.adoptSnapshot(10, "server-a", state, {
      "session-a": [waitA],
      "session-b": [waitBOld],
    });
    expect(res.adopted).toBe(true);
    state = res.next;

    // ACK delta arrives at seq 11 (still global revision R)
    const deltaRes = watermark.applyDelta(state, {
      type: "sessionWaitsUpdated",
      revision: 5,
      serverInstanceId: "server-a",
      seq: 11,
      sessionId: "session-b",
      waits: [waitBNew],
    });
    expect(deltaRes.applied).toBe(true);
    state = deltaRes.next;
    expect(state["session-b"]).toEqual([waitBNew]);

    // Stale snapshot at seq 10 (equal revision R) keeps newer B from seq 11
    res = watermark.adoptSnapshot(10, "server-a", state, {
      "session-a": [waitA],
      "session-b": [waitBOld],
    });
    expect(res.next["session-a"]).toEqual([waitA]);
    expect(res.next["session-b"]).toEqual([waitBNew]);

    // Older snapshot at seq 9 is rejected outright
    expect(watermark.adoptSnapshot(9, "server-a", state, {}).adopted).toBe(false);

    // Duplicate or older deltas for session-b are rejected
    expect(
      watermark.applyDelta(state, {
        type: "sessionWaitsUpdated",
        revision: 5,
        serverInstanceId: "server-a",
        seq: 11,
        sessionId: "session-b",
        waits: [],
      }).applied,
    ).toBe(false);

    // New serverInstanceId resets watermark cleanly
    res = watermark.adoptSnapshot(1, "server-b", state, { "session-a": [waitA] });
    expect(res.adopted).toBe(true);
    expect(res.next).toEqual({ "session-a": [waitA] });
    expect(watermark.currentBaselineSeq()).toBe(1);

    // Same-instance snapshot omitting sessionWaits keeps active waits intact
    res = watermark.adoptOptionalSnapshot(0, "server-b", res.next, undefined);
    expect(res.adopted).toBe(false);
    expect(res.next).toEqual({ "session-a": [waitA] });
    expect(watermark.currentBaselineSeq()).toBe(1);

    // Adopting a replacement server that omits sessionWaits clears stale waits and resets watermark
    res = watermark.adoptOptionalSnapshot(0, "server-legacy", res.next, undefined);
    expect(res.adopted).toBe(true);
    expect(res.next).toEqual({});
    expect(watermark.currentBaselineSeq()).toBeNull();
  });

  it("merges an initial shared-stream snapshot with earlier per-session replacement and removal deltas", () => {
    const waitA = makeDelegationWait({ sessionId: "session-a" });
    const waitBOld = makeTestRunWait({ sessionId: "session-b", title: "Before ACK" });
    const waitBNew = makeTestRunWait({ sessionId: "session-b", title: "After ACK" });

    // Case 1: delta replacement for B (seq 11) arrives before initial HTTP snapshot (seq 10)
    const replacementWatermark = new SessionWaitsWatermark();
    let state: SessionWaitsMap = {};
    const d1 = replacementWatermark.applyDelta(state, {
      type: "sessionWaitsUpdated",
      revision: 5,
      serverInstanceId: "server-a",
      seq: 11,
      sessionId: "session-b",
      waits: [waitBNew],
    });
    expect(d1.applied).toBe(true);
    state = d1.next;

    const snap1 = replacementWatermark.adoptSnapshot(10, "server-a", state, {
      "session-a": [waitA],
      "session-b": [waitBOld],
    });
    expect(snap1.adopted).toBe(true);
    expect(snap1.next["session-a"]).toEqual([waitA]);
    expect(snap1.next["session-b"]).toEqual([waitBNew]);

    // Case 2: delta removal for B (seq 11, waits=[]) arrives before initial HTTP snapshot (seq 10)
    const removalWatermark = new SessionWaitsWatermark();
    let state2: SessionWaitsMap = {};
    const d2 = removalWatermark.applyDelta(state2, {
      type: "sessionWaitsUpdated",
      revision: 5,
      serverInstanceId: "server-a",
      seq: 11,
      sessionId: "session-b",
      waits: [],
    });
    expect(d2.applied).toBe(true);
    state2 = d2.next;

    const snap2 = removalWatermark.adoptSnapshot(10, "server-a", state2, {
      "session-a": [waitA],
      "session-b": [waitBOld],
    });
    expect(snap2.adopted).toBe(true);
    expect(snap2.next).toEqual({ "session-a": [waitA] });
  });

  it("applies sessionWaitsUpdated deltas per session and removes empty sessions", () => {
    const initial: SessionWaitsMap = {};
    const wait = makeDelegationWait();
    const added = applySessionWaitsDelta(initial, {
      type: "sessionWaitsUpdated",
      revision: 5,
      serverInstanceId: "server-a",
      seq: 1,
      sessionId: wait.sessionId,
      waits: [wait],
    });
    expect(added[wait.sessionId]).toEqual([wait]);

    const cleared = applySessionWaitsDelta(added, {
      type: "sessionWaitsUpdated",
      revision: 5,
      serverInstanceId: "server-a",
      seq: 2,
      sessionId: wait.sessionId,
      waits: [],
    });
    expect(cleared).toEqual({});
    // Removing an already-absent session preserves referential equality
    expect(
      applySessionWaitsDelta(cleared, {
        type: "sessionWaitsUpdated",
        revision: 5,
        serverInstanceId: "server-a",
        seq: 3,
        sessionId: wait.sessionId,
        waits: [],
      }),
    ).toBe(cleared);
  });
});

describe("unified session wait rendering", () => {
  it("renders combined delegation and test-run waits with distinct done, attention, evidence, and unknown-turn-start facts", () => {
    const delegationWait = makeDelegationWait();
    const testRunWait = makeTestRunWait();
    const activity = describeSessionWaitActivity([delegationWait, testRunWait]);
    expect(activity?.label).toBe("is waiting for delegated sessions and test runs");
    expect(activity?.prompt).toContain("1/3 done, 1 needs attention");
    expect(activity?.prompt).toContain("del-claude (needs attention: held)");
    expect(activity?.prompt).toContain("resumed, awaiting evidence (turn start unknown)");
    expect(activity?.prompt).toContain("run-local-1 (passed, verdict pass, evidence rejected)");
    expect(activity?.prompt).toContain("run-local-2 (passed, verdict pass, evidence pending, awaiting record)");
  });

  it("shows missing records explicitly and never fabricates local evidence for remote runs", () => {
    const missingWait = makeDelegationWait({
      members: [{ id: "del-gone", origin: { kind: "local" }, condition: "unknown", reason: "recordMissing" }],
      satisfiedCount: 0,
      attentionCount: 0,
      totalCount: 1,
      title: null,
    });
    const remoteRunWait = makeTestRunWait({
      registration: "pending",
      delivery: "awaitingCondition",
      members: [
        {
          id: "run-remote-1",
          origin: { kind: "remote", hostId: "winb", hostGeneration: 2 },
          condition: "satisfied",
          reason: "passed",
          verdict: "pass",
        },
        {
          id: "run-local-refused",
          origin: { kind: "local" },
          condition: "satisfied",
          reason: "passed",
          verdict: "pass",
          evidence: "refusedByHost",
          awaitingRecord: false,
        },
      ],
      satisfiedCount: 2,
      totalCount: 2,
      title: null,
    });
    const prompt = formatSessionWaitsPrompt([missingWait, remoteRunWait])!;
    expect(prompt).toContain("del-gone (unknown: record missing)");
    expect(prompt).toContain("run-remote-1 (remote winb, passed, verdict pass)");
    expect(prompt).not.toContain("run-remote-1 (remote winb, passed, verdict pass, evidence");
    expect(prompt).toContain("run-local-refused (passed, verdict pass, evidence refused by host)");
  });

  it("performs zero HTTP reads and installs zero timers across renders and redraws", () => {
    const readSpy = vi.spyOn(runsApi, "readTestRun");
    const fetchSpy = vi.spyOn(globalThis, "fetch");
    const intervalSpy = vi.spyOn(globalThis, "setInterval");
    const waits = [makeDelegationWait(), makeTestRunWait()];
    const view = (list: SessionWaitView[]) => (
      <SessionWaitsContext.Provider value={{ "session-owner": list }}>
        <SessionActivityStrip session={{ id: "session-owner", agent: "Codex", status: "idle" }} />
        <SessionWaitIndicator sessionId="session-owner" status="idle" />
      </SessionWaitsContext.Provider>
    );
    const rendered = render(view(waits));
    rendered.rerender(view([makeDelegationWait()]));
    rendered.rerender(view([]));
    expect(screen.getByRole("status")).toHaveTextContent("Codex is idle");
    expect(readSpy).not.toHaveBeenCalled();
    expect(fetchSpy).not.toHaveBeenCalled();
    expect(intervalSpy).not.toHaveBeenCalled();
  });
});

it("distinguishes wait delivery from a pending condition and only names an accepted turn", () => {
  const started = makeDelegationWait({
    registration: "consumed",
    delivery: "started",
    resume: {
      milestone: "firstResume", promptId: "prompt-a", disposition: "accepted",
      messageId: "msg-a", turnGeneration: 4,
    },
  });
  const unknown = makeTestRunWait({
    registration: "consumed",
    delivery: "unknown",
    resume: {
      milestone: "recordFollowUp", promptId: "prompt-b", disposition: "ambiguous",
      messageId: "msg-b", turnGeneration: 5, reason: "Restart during handoff",
    },
  });
  expect(describeSessionWaitActivity([started])).toBeNull();
  const indicator = (waits: SessionWaitView[]) => (
    <SessionWaitsContext.Provider value={{ "session-owner": waits }}>
      <SessionWaitIndicator sessionId="session-owner" status="idle" />
    </SessionWaitsContext.Provider>
  );
  const canvas = render(indicator([started]));
  expect(canvas.container).toBeEmptyDOMElement();
  canvas.rerender(indicator([started, unknown]));
  expect(canvas.container).toHaveTextContent("Restart during handoff");
  expect(canvas.container).not.toHaveTextContent("message msg-a");
  expect(describeSessionWaitActivity([started, unknown])?.prompt).toContain("Restart during handoff");
  const details = formatSessionWaitsPrompt([started, unknown]);
  expect(details).toContain("Wait resume started");
  expect(details).toContain("message msg-a · turn 4");
  expect(details).toContain("Verification follow-up unknown");
  expect(details).toContain("run-local-1 (passed, verdict pass, evidence rejected)");
  expect(details).toContain("Restart during handoff");
  expect(details).not.toContain("turn 5");
});
