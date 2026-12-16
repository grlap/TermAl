import { describe, expect, it } from "vitest";

import { hasAgentOutputAfterLatestUserPrompt } from "./SessionPaneView.waiting-indicator";
import { formatSessionWaitsPrompt, type SessionWaitView } from "./session-waits";
import type { Message } from "./types";

function makeDelegationWait(
  id: string,
  overrides: Partial<SessionWaitView> = {},
): SessionWaitView {
  return {
    waitId: id,
    kind: "delegations",
    sessionId: "parent-session",
    mode: "all",
    createdAt: "2026-05-09T00:00:00Z",
    registration: "pending",
    members: [
      { id: `delegation-${id}`, origin: { kind: "local" }, condition: "outstanding", reason: "running" },
    ],
    satisfiedCount: 0,
    attentionCount: 0,
    totalCount: 1,
    delivery: "awaitingCondition",
    ...overrides,
  };
}

describe("formatSessionWaitsPrompt for delegation waits", () => {
  it("renders all pending delegation waits with titles, modes, and member order", () => {
    expect(
      formatSessionWaitsPrompt([
        makeDelegationWait("one", {
          members: [
            { id: "delegation-1", origin: { kind: "local" }, condition: "satisfied", reason: "completed" },
            { id: "delegation-2", origin: { kind: "local" }, condition: "outstanding", reason: "running" },
          ],
          satisfiedCount: 1,
          totalCount: 2,
          title: "review fan-in",
        }),
        makeDelegationWait("two", {
          mode: "any",
          title: "backend release gate",
        }),
      ]),
    ).toBe(
      "Waiting for all of 2 delegated sessions (1/2 done): delegation-1 (completed), delegation-2 (running) — review fan-in; Waiting for any of 1 delegated session (0/1 done): delegation-two (running) — backend release gate",
    );
  });

  it("omits empty or whitespace-only titles", () => {
    expect(
      formatSessionWaitsPrompt([
        makeDelegationWait("one", { title: "  " }),
        makeDelegationWait("two", { title: null }),
      ]),
    ).toBe(
      "Waiting for all of 1 delegated session (0/1 done): delegation-one (running); Waiting for all of 1 delegated session (0/1 done): delegation-two (running)",
    );
  });
});

describe("hasAgentOutputAfterLatestUserPrompt", () => {
  it("returns false before the optimistic send has produced agent output", () => {
    expect(
      hasAgentOutputAfterLatestUserPrompt([
        {
          id: "message-user",
          type: "text",
          author: "you",
          timestamp: "12:00",
          text: "Fix it",
        },
      ]),
    ).toBe(false);
  });

  it("returns true after the latest user prompt has a completed agent-side card", () => {
    const messages: Message[] = [
      {
        id: "message-user",
        type: "text",
        author: "you",
        timestamp: "12:00",
        text: "Fix it",
      },
      {
        id: "message-files",
        type: "fileChanges",
        author: "assistant",
        timestamp: "12:01",
        title: "Agent changed 1 file",
        files: [{ path: "ui/src/styles.css", kind: "modified" }],
      },
    ];

    expect(hasAgentOutputAfterLatestUserPrompt(messages)).toBe(true);
  });

  it("resets after a newer user prompt", () => {
    const messages: Message[] = [
      {
        id: "message-user-1",
        type: "text",
        author: "you",
        timestamp: "12:00",
        text: "First",
      },
      {
        id: "message-agent-1",
        type: "text",
        author: "assistant",
        timestamp: "12:01",
        text: "Done",
      },
      {
        id: "message-user-2",
        type: "text",
        author: "you",
        timestamp: "12:02",
        text: "Second",
      },
    ];

    expect(hasAgentOutputAfterLatestUserPrompt(messages)).toBe(false);
  });
});
