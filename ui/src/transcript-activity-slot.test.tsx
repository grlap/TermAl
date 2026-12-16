// Owns whole-turn labels, live-tail boundaries, accessibility and stable slot
// reservation tests. Browser activity checks own geometry and motion coverage.
import { act, cleanup, render } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { TranscriptActivitySlot, transcriptActivityLabel } from "./transcript-activity-slot";
import { isSessionAtLiveTail } from "./session-live-tail";
import { SessionWaitsContext } from "./session-waits-context";
import type { SessionWaitView } from "./session-waits";
import type { CommandMessage, Message, Session } from "./types";

function makeDelegationWaitView(id: string, title = "Review pending"): SessionWaitView {
  return {
    waitId: id,
    kind: "delegations",
    sessionId: "session",
    mode: "all",
    title,
    createdAt: "2026-05-09T00:00:00Z",
    registration: "pending",
    members: [{ id: `delegation-${id}`, origin: { kind: "local" }, condition: "outstanding", reason: "running" }],
    satisfiedCount: 0,
    attentionCount: 0,
    totalCount: 1,
    delivery: "awaitingCondition",
  };
}

function makeTestRunWaitView(overrides: Partial<SessionWaitView> = {}): SessionWaitView {
  return {
    waitId: "wait-one",
    kind: "testRuns",
    sessionId: "session-owner",
    mode: "all",
    title: "Wait for Engram verification settlement",
    createdAt: "2026-09-25T12:00:00Z",
    registration: "pending",
    members: [{ id: "test-one", origin: { kind: "local" }, condition: "outstanding", reason: "running", verdict: "none", evidence: "pending", awaitingRecord: false }],
    satisfiedCount: 0,
    attentionCount: 0,
    totalCount: 1,
    delivery: "awaitingCondition",
    ...overrides,
  };
}

const prompt: Message = { id: "prompt", author: "you", type: "text", timestamp: "10:00", text: "Work" };
const command: CommandMessage = { id: "command", author: "assistant", type: "command", timestamp: "10:01",
  command: "pwd", output: "", status: "running" };
const answer: Message = { id: "answer", author: "assistant", type: "text", timestamp: "10:02", text: "Answer" };
const pendingPrompts = [{ id: "next", timestamp: "10:03", text: "Next task" }];
function session(messages: Message[], overrides: Partial<Session> = {}): Session {
  return { id: "session", name: "Session", emoji: "", agent: "Codex", workdir: "/repo", model: "test",
    status: "active", preview: "", messages, ...overrides };
}
afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

function advanceActivity(ms = 5000) {
  act(() => vi.advanceTimersByTime(ms));
}

it("suppresses brief send and stop states but shows a delegation wait immediately", () => {
  vi.useFakeTimers();
  const idle = session([], { status: "idle" });
  const view = render(<TranscriptActivitySlot session={idle} isSending />);
  const slot = view.container.firstElementChild;
  advanceActivity(3000);
  expect(slot).toBeEmptyDOMElement();
  view.rerender(<TranscriptActivitySlot session={idle} isStopping />);
  advanceActivity(3000);
  expect(slot).toBeEmptyDOMElement();
  view.rerender(<TranscriptActivitySlot session={idle} sessionWaits={[makeDelegationWaitView("first")]} />);
  expect(slot).toHaveTextContent(/^Waiting$/);
  expect(slot?.querySelector(".message-activity-status")).toHaveAttribute("data-activity", "waiting");
  view.rerender(<TranscriptActivitySlot session={idle} />);
  expect(view.container.firstElementChild).toBe(slot);
  advanceActivity(3999);
  expect(slot).toHaveTextContent(/^Waiting$/);
  advanceActivity(1);
  expect(slot).toBeEmptyDOMElement();
});

it("switches immediately between work and waiting without reviving a superseded label", () => {
  vi.useFakeTimers();
  const idle = session([], { status: "idle" });
  const waits = { sessionWaits: [makeDelegationWaitView("first")] };
  const view = render(<TranscriptActivitySlot session={session([prompt])} />);
  const slot = view.container.firstElementChild!;
  const squares = slot.querySelector(".message-activity-squares");
  view.rerender(<TranscriptActivitySlot session={idle} {...waits} />);
  expect(slot).toHaveTextContent(/^Waiting$/);
  expect(slot.querySelector(".message-activity-squares")).toBe(squares);
  view.rerender(<TranscriptActivitySlot session={idle} />);
  expect(slot).toHaveTextContent(/^Waiting$/);
  view.rerender(<TranscriptActivitySlot session={session([prompt])} {...waits} />);
  expect(slot).toHaveTextContent(/^Agent is working$/);
  expect(slot.querySelector(".message-activity-squares")).toBe(squares);
});

it("shows a registered wait immediately and holds it from first display across progress updates", () => {
  vi.useFakeTimers();
  const wait = makeTestRunWaitView();
  const view = (waits: SessionWaitView[], status: Session["status"] = "idle") => {
    const map: Record<string, SessionWaitView[]> = {};
    for (const item of waits) {
      (map[item.sessionId] ??= []).push(item);
    }
    return (
      <SessionWaitsContext.Provider value={map}>
        <TranscriptActivitySlot session={session([], { id: wait.sessionId, status })} />
      </SessionWaitsContext.Provider>
    );
  };
  const rendered = render(view([wait]));
  const slot = rendered.container.firstElementChild;
  expect(slot).toHaveTextContent(/^Waiting$/);
  advanceActivity(3000);
  rendered.rerender(view([
    { ...wait, title: "Engram receipt received, settling" },
    makeTestRunWaitView({ waitId: "unrelated-wait", sessionId: wait.sessionId }),
  ]));
  expect(slot).toHaveTextContent(/^Waiting$/);
  rendered.rerender(view([makeTestRunWaitView({ sessionId: "other" })]));
  advanceActivity(999);
  expect(slot).toHaveTextContent(/^Waiting$/);
  advanceActivity(1);
  expect(slot).toBeEmptyDOMElement();
  rendered.rerender(view([wait], "approval"));
  advanceActivity();
  expect(slot).toBeEmptyDOMElement();
  rendered.rerender(view([]));
  expect(rendered.container.firstElementChild).toBe(slot);
  expect(slot).toBeEmptyDOMElement();
});

it("shows waiting on return to the live tail without leaking the hold to another session", () => {
  vi.useFakeTimers();
  const idle = session([], { status: "idle" });
  const wait = { sessionWaits: [makeDelegationWaitView("first")] };
  const view = render(<TranscriptActivitySlot session={{ ...idle, hasNewerHistory: true }} {...wait} />);
  expect(view.container.firstElementChild).toBeEmptyDOMElement();
  view.rerender(<TranscriptActivitySlot session={idle} {...wait} />);
  expect(view.container).toHaveTextContent(/^Waiting$/);
  view.rerender(<TranscriptActivitySlot session={{ ...idle, id: "other" }} />);
  expect(view.container.firstElementChild).toBeEmptyDOMElement();
});

it("shows working immediately and keeps the squares through command and text updates", () => {
  vi.useFakeTimers();
  const view = render(<TranscriptActivitySlot session={session([prompt])} />);
  const slot = view.container.firstElementChild!;
  expect(slot).toHaveTextContent("Agent is working");
  const squares = slot.querySelector(".message-activity-squares")!;
  expect(squares.children).toHaveLength(3);
  view.rerender(<TranscriptActivitySlot session={session([prompt, command])} />);
  advanceActivity();
  advanceActivity(4000);
  expect(slot).toHaveTextContent("Agent is working");
  view.rerender(<TranscriptActivitySlot session={session([prompt, answer])} />);
  expect(slot).toHaveTextContent("Agent is working");
  expect(slot.querySelector(".message-activity-squares")).toBe(squares);
});

it("keeps the visible sending indicator in place when the agent starts working", () => {
  vi.useFakeTimers();
  const view = render(<TranscriptActivitySlot session={session([], { status: "idle" })} isSending />);
  const slot = view.container.firstElementChild!;
  expect(slot).toBeEmptyDOMElement();
  advanceActivity();
  const squares = slot.querySelector(".message-activity-squares");
  expect(squares).not.toBeNull();
  advanceActivity(4000);
  view.rerender(<TranscriptActivitySlot session={session([prompt])} />);
  expect(slot).toHaveTextContent("Agent is working");
  expect(slot.querySelector(".message-activity-squares")).toBe(squares);
});

it("shows an active session immediately on return to its live tail", () => {
  vi.useFakeTimers();
  const active = session([prompt]);
  const view = render(<TranscriptActivitySlot session={{ ...active, hasNewerHistory: true }} />);
  expect(view.container.firstElementChild).toBeEmptyDOMElement();
  view.rerender(<TranscriptActivitySlot session={active} />);
  expect(view.container).toHaveTextContent("Agent is working");
  view.rerender(<TranscriptActivitySlot session={{ ...active, hasNewerHistory: true }} />);
  expect(view.container.firstElementChild).toBeEmptyDOMElement();
  view.rerender(<TranscriptActivitySlot session={session([], { id: "other", status: "idle", pendingPrompts })} />);
  expect(view.container.firstElementChild).toBeEmptyDOMElement();
  view.rerender(<TranscriptActivitySlot session={active} />);
  expect(view.container).toHaveTextContent("Agent is working");
});

it("gives current work priority over a recently displayed stopping indicator", () => {
  vi.useFakeTimers();
  const view = render(<TranscriptActivitySlot session={session([prompt])} isStopping />);
  const slot = view.container.firstElementChild!;
  expect(slot).toBeEmptyDOMElement();
  advanceActivity();
  expect(slot).toHaveTextContent("Agent is stopping");
  view.rerender(<TranscriptActivitySlot session={session([prompt])} />);
  expect(slot).toHaveTextContent("Agent is working");
  view.rerender(<TranscriptActivitySlot session={session([], { status: "idle" })} />);
  // Only the initial delay changes. The minimum display starts at first paint.
  advanceActivity(3999);
  expect(slot).toHaveTextContent("Agent is working");
  advanceActivity(1);
  expect(slot).toBeEmptyDOMElement();
});

it("does not restart the visible wait when overlapping records change order", () => {
  vi.useFakeTimers();
  const first = makeTestRunWaitView({ waitId: "first" });
  const second = makeTestRunWaitView({ waitId: "second", sessionId: first.sessionId });
  const view = (waits: SessionWaitView[]) => (
    <SessionWaitsContext.Provider value={waits.length ? { [first.sessionId]: waits } : {}}>
      <TranscriptActivitySlot session={session([], { id: first.sessionId, status: "idle" })} />
    </SessionWaitsContext.Provider>
  );
  const rendered = render(view([first]));
  expect(rendered.container).toHaveTextContent(/^Waiting$/);
  advanceActivity(4000);
  rendered.rerender(view([first, second]));
  rendered.rerender(view([second, first]));
  expect(rendered.container).toHaveTextContent(/^Waiting$/);
  rendered.rerender(view([]));
  expect(rendered.container.firstElementChild).toBeEmptyDOMElement();
});

it("shows activity throughout the turn regardless of streaming or resident turn evidence", () => {
  for (const messages of [[], [prompt], [answer], [prompt, answer], [command, answer, prompt],
    [prompt, command], [prompt, { ...command, status: "success" } as CommandMessage],
    [prompt, { ...command, status: "error" } as CommandMessage]]) {
    expect(transcriptActivityLabel(session(messages))).toBe("Agent is working");
  }
});

it.each(["initializing", "running", "completed", "error"] as const)(
  "keeps the line visible during %s parallel work", (status) => {
    const parallel: Message = { id: "parallel", author: "assistant", timestamp: "10:01", type: "parallelAgents",
      agents: [{ id: "child", source: "tool", title: "Tool", status }] };
    expect(transcriptActivityLabel(session([prompt, parallel]))).toBe("Agent is working");
  },
);

it.each(["Codex", "Claude", "OpenCode", "Cursor", "Gemini"] as const)(
  "uses the same working/stopping labels for %s", (agent) => {
    expect(transcriptActivityLabel(session([answer], { agent }))).toBe("Agent is working");
    expect(transcriptActivityLabel(session([answer], { agent, status: "stopping" }))).toBe("Agent is stopping");
  },
);

it("shows queue handoff but not a paused idle queue", () => {
  expect(transcriptActivityLabel(session([], { status: "idle", pendingPrompts }))).toBe("Agent is working");
  expect(transcriptActivityLabel(session([], { status: "idle", pendingPrompts, queuePaused: true }))).toBeNull();
  expect(transcriptActivityLabel(session([], { pendingPrompts, queuePaused: true }))).toBe("Agent is working");
});

it.each(["idle", "approval", "error"] as const)("is empty for %s without active work", (status) => {
  expect(transcriptActivityLabel(session([prompt], { status }))).toBeNull();
  if (status !== "idle") {
    expect(transcriptActivityLabel(session([prompt], { status, pendingPrompts }))).toBeNull();
  }
});

it("only treats windows reaching the live tail as current", () => {
  expect(isSessionAtLiveTail(session([prompt]))).toBe(true);
  expect(isSessionAtLiveTail(session([prompt], { messageCount: 1 }))).toBe(true);
  expect(isSessionAtLiveTail(session([prompt], { hasNewerHistory: true }))).toBe(false);
  expect(isSessionAtLiveTail(session([prompt], { hasNewerHistory: false, messageCount: 3 }))).toBe(false);
  expect(isSessionAtLiveTail(session([prompt], { messageCount: 3, messageStartIndex: 2 }))).toBe(true);
  expect(isSessionAtLiveTail(session([prompt], { hasNewerHistory: true, messageCount: 3, messageStartIndex: 2 }))).toBe(false);
});

it("keeps historical active, stopping and queued windows empty", () => {
  for (const status of ["active", "stopping", "idle"] as const) {
    expect(transcriptActivityLabel(session([prompt], { status, pendingPrompts, hasNewerHistory: true }))).toBeNull();
    expect(transcriptActivityLabel(session([prompt], { status, pendingPrompts, messageCount: 3 }))).toBeNull();
  }
  expect(transcriptActivityLabel(null)).toBeNull();
});

it("leaves session announcements to the activity strip", () => {
  vi.useFakeTimers();
  const view = render(<TranscriptActivitySlot session={session([prompt])} />);
  advanceActivity();
  const slot = view.container.firstElementChild!;
  expect(slot).toHaveTextContent("Agent is working");
  expect(slot).toHaveAttribute("aria-hidden", "true");
  expect(slot).not.toHaveAttribute("aria-live");
  expect(slot).not.toHaveAttribute("role");
  expect(view.queryByRole("status")).toBeNull();
});

it("keeps the same reserved DOM node through every activity state", () => {
  vi.useFakeTimers();
  const view = render(<TranscriptActivitySlot session={session([prompt])} />);
  advanceActivity();
  const slot = view.container.firstElementChild as HTMLElement;
  const squares = slot.querySelector(".message-activity-squares")!;
  expect(squares.children).toHaveLength(3);
  for (const value of [session([prompt]), session([prompt, answer]), session([prompt, command]),
    session([], { status: "stopping" }), session([], { status: "idle", pendingPrompts }),
    session([], { status: "idle", pendingPrompts, queuePaused: true }),
    session([], { status: "approval" }), session([], { status: "error" }),
    session([prompt], { hasNewerHistory: true }), session([], { status: "idle" })]) {
    view.rerender(<TranscriptActivitySlot session={value} />);
    expect(view.container.firstElementChild).toBe(slot);
  }
  advanceActivity(4000);
  expect(slot).toBeEmptyDOMElement();
});
