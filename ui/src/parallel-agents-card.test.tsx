// Owns: focused helper and component coverage for parallel-agent message cards.
// Does not own: MessageCard dispatch, delegation side effects, or message virtualization.
// Split from: ui/src/MessageCard.test.tsx.

import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import {
  ParallelAgentsCard,
  parallelAgentDetail,
  parallelAgentStatusLabel,
  parallelAgentStatusTone,
  parallelAgentsHeading,
  parallelAgentsSummary,
} from "./parallel-agents-card";
import type { ParallelAgentsMessage } from "./types";

function makeParallelAgentsMessage(
  agents: ParallelAgentsMessage["agents"],
): ParallelAgentsMessage {
  return {
    id: "parallel-agents-message",
    type: "parallelAgents",
    author: "assistant",
    timestamp: "10:00",
    agents,
  };
}

describe("parallel-agent card helpers", () => {
  it("summarizes active, completed, and failed agent mixes", () => {
    const message = makeParallelAgentsMessage([
      {
        id: "agent-a",
        source: "delegation",
        status: "completed",
        title: "Done",
      },
      {
        id: "agent-b",
        source: "delegation",
        status: "error",
        title: "Failed",
      },
      {
        id: "agent-c",
        source: "delegation",
        status: "running",
        title: "Running",
      },
    ]);

    expect(parallelAgentsHeading(message)).toBe("Running 3 agents");
    expect(parallelAgentsSummary(message)).toBe("1 done · 1 failed · 1 active");
  });

  it("uses singular and plural completed headings", () => {
    expect(
      parallelAgentsHeading(
        makeParallelAgentsMessage([
          {
            id: "agent-a",
            source: "delegation",
            status: "completed",
            title: "Done",
          },
        ]),
      ),
    ).toBe("1 agent completed");
    expect(
      parallelAgentsHeading(
        makeParallelAgentsMessage([
          {
            id: "agent-a",
            source: "delegation",
            status: "completed",
            title: "Done",
          },
          {
            id: "agent-b",
            source: "delegation",
            status: "completed",
            title: "Also done",
          },
        ]),
      ),
    ).toBe("2 agents completed");
  });

  it("summarizes failed-only and mixed settled states", () => {
    expect(
      parallelAgentsSummary(
        makeParallelAgentsMessage([
          {
            id: "agent-a",
            source: "delegation",
            status: "error",
            title: "Failed",
          },
        ]),
      ),
    ).toBe("1 failed");
    expect(
      parallelAgentsSummary(
        makeParallelAgentsMessage([
          {
            id: "agent-a",
            source: "delegation",
            status: "completed",
            title: "Done",
          },
          {
            id: "agent-b",
            source: "delegation",
            status: "error",
            title: "Failed",
          },
        ]),
      ),
    ).toBe("1 completed · 1 failed");
  });

  it("handles an empty agent list consistently", () => {
    const message = makeParallelAgentsMessage([]);

    expect(parallelAgentsHeading(message)).toBe("0 agents completed");
    expect(parallelAgentsSummary(message)).toBe("All task agents completed.");
  });

  it("maps status labels and tones", () => {
    expect(parallelAgentStatusLabel("initializing")).toBe("initializing");
    expect(parallelAgentStatusLabel("running")).toBe("running");
    expect(parallelAgentStatusLabel("completed")).toBe("completed");
    expect(parallelAgentStatusLabel("error")).toBe("failed");

    expect(parallelAgentStatusTone("initializing")).toBe("active");
    expect(parallelAgentStatusTone("running")).toBe("active");
    expect(parallelAgentStatusTone("completed")).toBe("idle");
    expect(parallelAgentStatusTone("error")).toBe("error");
  });

  it("uses explicit details before fallback text", () => {
    expect(
      parallelAgentDetail({
        id: "agent-a",
        source: "delegation",
        status: "running",
        title: "Running",
        detail: "Inspecting changes",
      }),
    ).toBe("Inspecting changes");
    expect(
      parallelAgentDetail({
        id: "agent-b",
        source: "delegation",
        status: "running",
        title: "Running",
      }),
    ).toBe("Initializing...");
    expect(
      parallelAgentDetail({
        id: "agent-c",
        source: "delegation",
        status: "error",
        title: "Failed",
        detail: "   ",
      }),
    ).toBe("Task failed.");
  });
});

describe("ParallelAgentsCard component", () => {
  const LONG_SOURCE_ID_DETAIL =
    'Reviewed candidate source_id={"commit":"fa488a20b4ccbeb946fc76c541d3144f6111deec","tree":"c24d734c9266da16d540ddc0bd19d62d183d1310","git_delta":{"sha256":"5430cbcb9ad1e16d540ddc0bd19d62d183d1310c24d734c9266da16d540ddc0bd","dirty":false,"gitlinks":[]}} resultId=review-result-814ca6a3f172f9e2d230250fee0482e40915aacb2bf6abab1d7cb97591b52af9';
  const LONG_TITLE =
    "Review_delegation_candidate_fa488a20b4ccbeb946fc76c541d3144f6111deec";

  it("preserves full source_id detail, title, status, and usable controls when expanded", () => {
    const onOpenAgentSession = vi.fn();
    const onInsertAgentResult = vi.fn();
    const message = makeParallelAgentsMessage([
      {
        id: "delegation-completed",
        source: "delegation",
        status: "completed",
        title: LONG_TITLE,
        detail: LONG_SOURCE_ID_DETAIL,
      },
    ]);

    const { container } = render(
      <ParallelAgentsCard
        message={message}
        onOpenAgentSession={onOpenAgentSession}
        onInsertAgentResult={onInsertAgentResult}
      />,
    );

    const toggle = screen.getByRole("button", { name: "Show tasks" });
    fireEvent.click(toggle);

    expect(screen.getByRole("button", { name: "Hide tasks" })).toHaveAttribute(
      "aria-expanded",
      "true",
    );

    const titleEl = container.querySelector(".parallel-agent-title");
    const statusEl = container.querySelector(".parallel-agent-status");
    const detailEl = container.querySelector(".parallel-agent-detail");

    expect(titleEl?.textContent).toBe(LONG_TITLE);
    expect(statusEl?.textContent?.trim()).toBe("completed");
    expect(detailEl?.textContent).toBe(LONG_SOURCE_ID_DETAIL);

    fireEvent.click(screen.getByRole("button", { name: "Open session" }));
    fireEvent.click(screen.getByRole("button", { name: "Insert result" }));
    expect(onOpenAgentSession).toHaveBeenCalledWith("delegation-completed");
    expect(onInsertAgentResult).toHaveBeenCalledWith("delegation-completed");

    fireEvent.click(screen.getByRole("button", { name: "Hide tasks" }));
    expect(container.querySelector(".parallel-agents-tree")).toBeNull();
  });

  it("preserves search highlights across soft-break tokens in long source_id details", () => {
    const message = makeParallelAgentsMessage([
      {
        id: "delegation-search",
        source: "delegation",
        status: "completed",
        title: "Codex review",
        detail: LONG_SOURCE_ID_DETAIL,
      },
    ]);

    const { container } = render(
      <ParallelAgentsCard
        message={message}
        searchQuery="git_delta"
        searchHighlightTone="active"
      />,
    );

    const detailEl = container.querySelector(".parallel-agent-detail");
    const highlight = detailEl?.querySelector("mark.search-highlight");

    expect(detailEl?.textContent).toBe(LONG_SOURCE_ID_DETAIL);
    expect(highlight).toHaveClass("is-active");
    expect(highlight?.textContent).toBe("git_delta");
  });
});
