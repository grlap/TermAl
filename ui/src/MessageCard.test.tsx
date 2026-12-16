import { act, fireEvent, render, screen, within } from "@testing-library/react";
import { StrictMode } from "react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";

import { DeferredHeavyContentActivationProvider } from "./deferred-heavy-content-activation";
import { MessageCard } from "./message-cards";
import { MessageSourceSessionNavigationContext } from "./message-source-session-navigation";
import { PendingPromptCard } from "./panels/session-activity-cards";
import { MessageMetaMarkerMenuProvider } from "./message-meta-marker-menu-context";
import {
  DEFERRED_RENDER_RESUME_EVENT,
  DEFERRED_RENDER_SUSPENDED_ATTRIBUTE,
} from "./deferred-render";
import type {
  ApprovalMessage,
  CommandMessage,
  CodexAppRequestMessage,
  DiffMessage,
  FileChangesMessage,
  McpElicitationRequestMessage,
  ParallelAgentsMessage,
  Session,
  TextMessage,
  ThinkingMessage,
  UserInputRequestMessage,
} from "./types";

vi.mock("./api", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./api")>();
  return {
    ...actual,
    listMailboxes: vi.fn().mockResolvedValue([]),
  };
});

describe("MessageCard", () => {
  it("keeps the transcript clock compact for dated replies and older messages", () => {
    const message: TextMessage = {
      id: "reply",
      type: "text",
      author: "assistant",
      timestamp: "2026-11-30 23:59:59",
      text: "Answer",
    };
    const callbacks = { onApprovalDecision: vi.fn(), onUserInputSubmit: vi.fn() };
    const { rerender } = render(<MessageCard {...callbacks} message={message} />);
    expect(screen.getByText("23:59:59")).toBeVisible();
    rerender(<MessageCard {...callbacks} message={{ ...message, timestamp: "09:12" }} />);
    expect(screen.getByText("09:12")).toBeVisible();
  });

  it("leaves progress decoration to the trailing activity line through appends and settling", () => {
    const message: TextMessage = {
      id: "progress-answer",
      type: "text",
      author: "assistant",
      timestamp: "10:00",
      text: "Answer in progress",
    };
    const callbacks = {
      onApprovalDecision: vi.fn(),
      onUserInputSubmit: vi.fn(),
    };
    const { container, rerender } = render(
      <MessageCard
        {...callbacks}
        message={message}
        isStreamingAssistantTextMessage
      />,
    );
    expect(container.querySelector(".assistant-response-progress")).toBeNull();
    const updatedMessage = {
      ...message,
      text: "Answer in progress with more text",
    };
    rerender(
      <MessageCard
        {...callbacks}
        message={updatedMessage}
        isStreamingAssistantTextMessage
      />,
    );
    expect(container.querySelector(".assistant-response-progress")).toBeNull();
    rerender(<MessageCard {...callbacks} message={updatedMessage} />);
    expect(container.querySelector(".assistant-response-progress")).toBeNull();
    expect(screen.getByText(updatedMessage.text)).toBeInTheDocument();
  });

  it("does not add progress squares during search, on settled answers or user prompts", () => {
    const message: TextMessage = {
      id: "progress-search",
      type: "text",
      author: "assistant",
      timestamp: "10:00",
      text: "An answer",
    };
    const callbacks = {
      onApprovalDecision: vi.fn(),
      onUserInputSubmit: vi.fn(),
    };
    const { container, rerender } = render(<MessageCard {...callbacks} message={message} />);
    expect(container.querySelector(".assistant-response-progress")).toBeNull();
    rerender(
      <MessageCard
        {...callbacks}
        message={message}
        searchQuery="answer"
        isStreamingAssistantTextMessage
      />,
    );
    expect(
      container.querySelector(".assistant-response-progress"),
    ).toBeNull();
    rerender(
      <MessageCard
        {...callbacks}
        message={{ ...message, author: "you" }}
        isStreamingAssistantTextMessage
      />,
    );
    expect(container.querySelector(".assistant-response-progress")).toBeNull();
  });

  it("stabilizes transient streaming Markdown shrink through MessageCard wiring", () => {
    const originalResizeObserver = globalThis.ResizeObserver;
    const originalRequestAnimationFrame = window.requestAnimationFrame;
    const originalCancelAnimationFrame = window.cancelAnimationFrame;
    // Track all observers registered by the Markdown height guard.
    const resizeCallbacks = new Set<ResizeObserverCallback>();
    const resizeCallback: ResizeObserverCallback = (entries, observer) => {
      for (const callback of resizeCallbacks) callback(entries, observer);
    };
    let unmount: (() => void) | null = null;
    let nextFrameId = 1;
    const animationFrames = new Map<number, FrameRequestCallback>();
    class ResizeObserverHarness {
      callback: ResizeObserverCallback;
      constructor(callback: ResizeObserverCallback) {
        this.callback = callback;
      }

      observe() {
        resizeCallbacks.add(this.callback);
      }
      disconnect() {
        resizeCallbacks.delete(this.callback);
      }
      unobserve() {}
    }
    globalThis.ResizeObserver =
      ResizeObserverHarness as unknown as typeof ResizeObserver;
    window.requestAnimationFrame = (callback) => {
      const frameId = nextFrameId;
      nextFrameId += 1;
      animationFrames.set(frameId, callback);
      return frameId;
    };
    window.cancelAnimationFrame = (frameId) => {
      animationFrames.delete(frameId);
    };

    const runNextAnimationFrame = (timestamp: number) => {
      const nextFrame = animationFrames.entries().next().value;
      if (!nextFrame) {
        throw new Error("Expected a pending animation frame");
      }
      animationFrames.delete(nextFrame[0]);
      act(() => nextFrame[1](timestamp));
    };

    try {
      const rendered = render(
        <section className="message-stack">
          <MessageCard
            message={{
              id: "streaming-message-1",
              type: "text",
              author: "assistant",
              timestamp: "10:00",
              text: "Streaming response",
            }}
            isStreamingAssistantTextMessage
            onApprovalDecision={vi.fn()}
            onUserInputSubmit={vi.fn()}
          />
        </section>,
      );
      unmount = rendered.unmount;
      const floor = rendered.container.querySelector(
        ".streaming-markdown-height-floor",
      );
      const content = rendered.container.querySelector(
        ".streaming-markdown-height-content",
      );
      const messageStack = rendered.container.querySelector(".message-stack");
      if (
        !(floor instanceof HTMLElement) ||
        !(content instanceof HTMLElement) ||
        !(messageStack instanceof HTMLElement)
      ) {
        throw new Error("Streaming height test fixture did not render");
      }

      let renderedHeight = 180;
      content.getBoundingClientRect = () =>
        ({ height: renderedHeight }) as DOMRect;
      act(() => {
        resizeCallback?.([], {} as ResizeObserver);
      });
      expect(floor.style.minHeight).toBe("180px");
      expect(floor).toHaveClass("is-holding-streaming-height");

      renderedHeight = 112;
      act(() => {
        resizeCallback?.([], {} as ResizeObserver);
      });
      expect(floor.style.minHeight).toBe("180px");
      expect(floor).toHaveClass("is-holding-streaming-height");

      renderedHeight = 236;
      act(() => {
        resizeCallback?.([], {} as ResizeObserver);
      });
      expect(floor.style.minHeight).toBe("236px");

      const repinRequests: Event[] = [];
      messageStack.addEventListener(
        "termal:message-stack-bottom-repin-request",
        (event) => repinRequests.push(event),
      );

      // A genuinely large collapse is adopted immediately rather than held
      // as blank space for the rest of the turn.
      renderedHeight = 80;
      act(() => {
        resizeCallback?.([], {} as ResizeObserver);
      });
      expect(floor.style.minHeight).toBe("80px");
      expect(repinRequests).toHaveLength(1);
      expect((repinRequests[0] as CustomEvent).detail).toMatchObject({
        beforePaint: true,
      });

      // Reusing the tree position for another streaming message resets the
      // previous message's floor instead of leaking its height.
      renderedHeight = 44;
      rendered.rerender(
        <section className="message-stack">
          <MessageCard
            message={{
              id: "streaming-message-2",
              type: "text",
              author: "assistant",
              timestamp: "10:01",
              text: "Different streaming response",
            }}
            isStreamingAssistantTextMessage
            onApprovalDecision={vi.fn()}
            onUserInputSubmit={vi.fn()}
          />
        </section>,
      );
      expect(floor.style.minHeight).toBe("44px");

      rendered.rerender(
        <section className="message-stack">
          <MessageCard
            message={{
              id: "streaming-message-2",
              type: "text",
              author: "assistant",
              timestamp: "10:01",
              text: "Settled response",
            }}
            isStreamingAssistantTextMessage={false}
            onApprovalDecision={vi.fn()}
            onUserInputSubmit={vi.fn()}
          />
        </section>,
      );

      // Settling retains the streaming floor until two consecutive frames
      // agree on the final height. A late final-render growth restarts that
      // streak instead of producing an upward clamp followed by a downward
      // bottom-follow correction.
      expect(floor.style.minHeight).toBe("44px");
      expect(repinRequests).toHaveLength(1);
      runNextAnimationFrame(1_000);
      expect(floor.style.minHeight).toBe("44px");

      renderedHeight = 46;
      act(() => {
        resizeCallback?.([], {} as ResizeObserver);
      });
      runNextAnimationFrame(1_000 + 1000 / 60);
      expect(floor.style.minHeight).toBe("46px");
      expect(repinRequests).toHaveLength(1);

      runNextAnimationFrame(1_000 + (2 * 1000) / 60);
      expect(floor.style.minHeight).toBe("");
      expect(floor).not.toHaveClass("is-holding-streaming-height");
      expect(animationFrames.size).toBe(0);
      expect(repinRequests).toHaveLength(2);
      expect((repinRequests[1] as CustomEvent).detail).toMatchObject({
        beforePaint: true,
      });

      // A renderer that keeps reporting layout invalidations must not leave
      // the reserved height (and its per-frame measurement loop) alive
      // indefinitely after streaming ends.
      renderedHeight = 52;
      rendered.rerender(
        <section className="message-stack">
          <MessageCard
            message={{
              id: "streaming-message-3",
              type: "text",
              author: "assistant",
              timestamp: "10:02",
              text: "Another streaming response",
            }}
            isStreamingAssistantTextMessage
            onApprovalDecision={vi.fn()}
            onUserInputSubmit={vi.fn()}
          />
        </section>,
      );
      act(() => {
        resizeCallback?.([], {} as ResizeObserver);
      });
      expect(floor).toHaveClass("is-holding-streaming-height");

      rendered.rerender(
        <section className="message-stack">
          <MessageCard
            message={{
              id: "streaming-message-3",
              type: "text",
              author: "assistant",
              timestamp: "10:02",
              text: "Another settled response",
            }}
            isStreamingAssistantTextMessage={false}
            onApprovalDecision={vi.fn()}
            onUserInputSubmit={vi.fn()}
          />
        </section>,
      );
      for (let frame = 0; frame < 11; frame += 1) {
        act(() => {
          resizeCallback?.([], {} as ResizeObserver);
        });
        runNextAnimationFrame(2_000 + frame * (1000 / 60));
        expect(floor).toHaveClass("is-holding-streaming-height");
      }
      act(() => {
        resizeCallback?.([], {} as ResizeObserver);
      });
      runNextAnimationFrame(2_000 + 11 * (1000 / 60));
      expect(floor.style.minHeight).toBe("");
      expect(floor).not.toHaveClass("is-holding-streaming-height");
      expect(animationFrames.size).toBe(0);
      expect(repinRequests).toHaveLength(3);
    } finally {
      unmount?.();
      if (originalResizeObserver === undefined) {
        delete (globalThis as Partial<typeof globalThis>).ResizeObserver;
      } else {
        globalThis.ResizeObserver = originalResizeObserver;
      }
      window.requestAnimationFrame = originalRequestAnimationFrame;
      window.cancelAnimationFrame = originalCancelAnimationFrame;
    }
  });

  it("disables non-head pending approval actions", () => {
    const message: ApprovalMessage = {
      id: "approval-later",
      type: "approval",
      author: "assistant",
      timestamp: "10:00",
      title: "Later approval",
      command: "touch later",
      detail: "Wait for the earlier approval.",
      decision: "pending",
    };

    render(
      <MessageCard
        message={message}
        approvalActionsEnabled={false}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    expect(screen.getByRole("button", { name: "Approve" })).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "Approve for session" }),
    ).toBeDisabled();
    expect(screen.getByRole("button", { name: "Reject" })).toBeDisabled();
    expect(screen.getByRole("status")).toHaveTextContent(
      "Resolve the earlier approval before responding to this request.",
    );
  });

  it("shows only approval decisions offered by the agent", () => {
    const message: ApprovalMessage = {
      id: "approval-capabilities",
      type: "approval",
      author: "assistant",
      timestamp: "10:00",
      title: "Scoped approval",
      command: "touch scoped",
      detail: "The agent offered turn approval or rejection.",
      decision: "pending",
      supportedDecisions: ["accepted", "rejected"],
    };

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    expect(screen.getByRole("button", { name: "Approve" })).toBeEnabled();
    expect(
      screen.queryByRole("button", { name: "Approve for session" }),
    ).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Reject" })).toBeEnabled();
  });

  it("shows a command badge for slash-expanded prompts", () => {
    const message: TextMessage = {
      id: "message-1",
      type: "text",
      author: "you",
      timestamp: "10:00",
      text: "/review-code",
      expandedText: "Review staged and unstaged changes.",
    };

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    expect(screen.getByText("Command")).toBeInTheDocument();
  });

  it("does not show a command badge for regular user prompts", () => {
    const message: TextMessage = {
      id: "message-2",
      type: "text",
      author: "you",
      timestamp: "10:01",
      text: "Please inspect the changes.",
    };

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    expect(screen.queryByText("Command")).not.toBeInTheDocument();
  });

  it("labels a peer message with the sender session name instead of 'You'", () => {
    const message: TextMessage = {
      id: "message-peer",
      type: "text",
      author: "you",
      timestamp: "10:05",
      text: "Hello from another session",
      source: { sessionId: "session-4753", name: "Kadry" },
    };

    const { container } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    const author = container.querySelector(".message-meta-author");
    expect(author).toHaveTextContent("Kadry");
    expect(author).not.toHaveTextContent("You");
    // A peer message keeps the user bubble styling; only the label changes.
    expect(author).toHaveClass("message-meta-author-user");
    expect(container.querySelector("article.bubble-you")).not.toBeNull();
    expect(
      screen.queryByRole("button", { name: "Show full message" }),
    ).not.toBeInTheDocument();
  });

  it("renders the durable mailbox link for structured mailbox sources", () => {
    const message: TextMessage = {
      id: "message-mailbox",
      type: "text",
      author: "you",
      timestamp: "10:05",
      text: [
        "[TermAl mailbox notification]",
        "Mailbox `mailbox-1` has 2 unread message(s). Latest inbound: #3 from Sol.",
        "Topic: architecture",
        "Read: `termal_read_mailbox`; acknowledge after processing.",
      ].join("\n"),
      source: {
        kind: "mailbox",
        sessionId: "session-sol",
        name: "Sol",
        mailbox: {
          mailboxId: "mailbox-1",
          messageId: "mailbox-message-3",
          sequence: 3,
          unreadCount: 2,
        },
      },
    };

    render(
      <MessageCard
        message={message}
        mailboxViewerSessionId="session-fable"
        onOpenMailbox={vi.fn()}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    expect(
      screen.getByRole("button", { name: "Open mailbox →" }),
    ).toBeInTheDocument();
    expect(screen.queryByText(/Read:/i)).toBeNull();
    expect(screen.queryByText("termal_read_mailbox")).toBeNull();
  });

  it.each(["transcript", "queued"])("opens the mailbox header session name in a %s card", async (kind) => {
    const target: Session = {
      id: "source-session", name: "Engram::Merger", emoji: "", agent: "Codex",
      workdir: "/repo", model: "gpt", status: "idle", preview: "", messages: [],
    };
    const message: TextMessage = {
      id: `header-${kind}`, type: "text", author: "you", timestamp: "10:05", text: "wake",
      source: { kind: "mailbox", name: target.name, sessionId: target.id,
        mailbox: { mailboxId: `header-mailbox-${kind}`, messageId: "wake-1", sequence: 1, unreadCount: 1 } },
    };
    const onOpenSession = vi.fn();
    const onOpenMailbox = vi.fn();
    const openMarkerMenu = vi.fn();
    const user = userEvent.setup();
    const { container } = render(
      <MessageSourceSessionNavigationContext.Provider value={{ onOpenSession, sessionLookup: new Map([[target.id, target]]) }}>
        <MessageMetaMarkerMenuProvider>
          <div onClick={openMarkerMenu} onKeyDown={openMarkerMenu}>
            {kind === "queued" ? (
              <PendingPromptCard prompt={message} sessionId="viewer" onOpenMailbox={onOpenMailbox} />
            ) : (
              <MessageCard message={message} mailboxViewerSessionId="viewer" onOpenMailbox={onOpenMailbox}
                onApprovalDecision={vi.fn()} onUserInputSubmit={vi.fn()} />
            )}
          </div>
        </MessageMetaMarkerMenuProvider>
      </MessageSourceSessionNavigationContext.Provider>,
    );
    const header = container.querySelector(".message-meta")! as HTMLElement;
    const name = within(header).getByRole("button", { name: "Open session Engram::Merger" });
    await user.click(name);
    expect(onOpenSession).toHaveBeenCalledExactlyOnceWith(target.id);
    expect(openMarkerMenu).not.toHaveBeenCalled();
    name.focus();
    await user.keyboard("{Enter}");
    expect(onOpenSession).toHaveBeenCalledTimes(2);
    expect(openMarkerMenu).not.toHaveBeenCalled();
    fireEvent.click(container.querySelector(".mailbox-message-sender")!);
    expect(onOpenSession).toHaveBeenCalledTimes(2);
    fireEvent.click(screen.getByRole("button", { name: "Open mailbox →" }));
    expect(onOpenMailbox).toHaveBeenCalledExactlyOnceWith(message.source!.mailbox!.mailboxId);
    expect(onOpenSession).toHaveBeenCalledTimes(2);
  });

  it.each([undefined, "unknown-session", "remote-unavailable-session"])(
    "keeps an unavailable mailbox header target as text (%s)", (sessionId) => {
      const onOpenSession = vi.fn();
      const onOpenMailbox = vi.fn();
      const { container } = render(
        <MessageSourceSessionNavigationContext.Provider value={{ onOpenSession, sessionLookup: new Map() }}>
          <MessageCard message={{ id: `missing-${sessionId}`, type: "text", author: "you", timestamp: "10:05", text: "wake",
            source: { kind: "mailbox", name: "Unavailable peer", sessionId,
              mailbox: { mailboxId: "missing-mailbox", messageId: "wake-1", sequence: 1, unreadCount: 1 } } }}
            mailboxViewerSessionId="viewer" onOpenMailbox={onOpenMailbox}
            onApprovalDecision={vi.fn()} onUserInputSubmit={vi.fn()} />
        </MessageSourceSessionNavigationContext.Provider>,
      );
      expect(container.querySelector(".message-meta-author")).toHaveTextContent("Unavailable peer");
      expect(screen.queryByRole("button", { name: /Open session/ })).toBeNull();
      fireEvent.click(container.querySelector(".message-meta-author")!);
      expect(onOpenSession).not.toHaveBeenCalled();
      fireEvent.click(screen.getByRole("button", { name: "Open mailbox →" }));
      expect(onOpenMailbox).toHaveBeenCalledExactlyOnceWith("missing-mailbox");
    },
  );

  it("collapses a long peer message and provides a bottom hide control", () => {
    const finalFinding = "Final peer finding remains hidden until expansion.";
    const message: TextMessage = {
      id: "message-peer-long",
      type: "text",
      author: "you",
      timestamp: "10:06",
      text: [
        "Greg asked me to review the design and send you the findings.",
        "",
        "Detailed finding. ".repeat(45),
        finalFinding,
      ].join("\n"),
      source: { sessionId: "session-investor", name: "Investor" },
    };

    const { container } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    expect(container.querySelector(".message-meta-author")).toHaveTextContent(
      "Investor",
    );
    expect(
      screen.getByText(
        "Greg asked me to review the design and send you the findings.",
      ),
    ).toBeInTheDocument();
    expect(screen.queryByText(finalFinding)).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Show full message" }));

    expect(container.querySelector(".long-peer-message")).toHaveClass(
      "is-expanded",
    );
    expect(
      container.querySelector(".long-peer-message-copy"),
    ).toHaveTextContent(finalFinding);

    fireEvent.click(
      screen.getByRole("button", {
        name: "Hide full peer message from bottom",
      }),
    );
    expect(container.querySelector(".long-peer-message")).not.toHaveClass(
      "is-expanded",
    );
  });

  it("labels and collapses a mixed-sender peer message batch", () => {
    const finalFinding = "Second sender's finding stays hidden initially.";
    const message: TextMessage = {
      id: "message-peer-batch",
      type: "text",
      author: "you",
      timestamp: "10:07",
      text: [
        "[TermAl cross-session message batch]",
        "2 pending messages, FIFO, newest last.",
        "Detailed first sender message. ".repeat(30),
        finalFinding,
      ].join("\n"),
      source: { kind: "peerBatch", name: "Peer queue" },
    };

    const { container } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    expect(container.querySelector(".message-meta-author")).toHaveTextContent(
      "Peer queue",
    );
    expect(screen.queryByText(finalFinding)).not.toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Show full message" }),
    ).toBeInTheDocument();
  });

  it("does not let an ordinary peer spoof batch attribution with message text", () => {
    const message: TextMessage = {
      id: "message-peer-prefix-spoof",
      type: "text",
      author: "you",
      timestamp: "10:08",
      text: "[TermAl cross-session message batch]\nThis is still one sender.",
      source: {
        sessionId: "session-legal",
        name: "LegalCodex",
      },
    };

    const { container } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    expect(container.querySelector(".message-meta-author")).toHaveTextContent(
      "LegalCodex",
    );
    expect(
      container.querySelector(".message-meta-author"),
    ).not.toHaveTextContent("Peer queue");
  });

  it("falls back to 'You' when a peer source carries an empty name", () => {
    const message: TextMessage = {
      id: "message-peer-empty-name",
      type: "text",
      author: "you",
      timestamp: "10:06",
      text: "Nameless peer",
      source: { sessionId: "session-0000", name: "   " },
    };

    const { container } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    expect(container.querySelector(".message-meta-author")).toHaveTextContent(
      "You",
    );
  });

  it("labels an ordinary user message 'You' when it has no peer source", () => {
    const message: TextMessage = {
      id: "message-plain-you",
      type: "text",
      author: "you",
      timestamp: "10:07",
      text: "My own prompt",
    };

    const { container } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    expect(container.querySelector(".message-meta-author")).toHaveTextContent(
      "You",
    );
  });

  it("adds non-destructive soft breaks to long paths in user bubbles", () => {
    const path =
      "supabase/migrations/20260821000000_restore_explicit_public_table_grants.sql";
    const message: TextMessage = {
      id: "message-long-path",
      type: "text",
      author: "you",
      timestamp: "20:43",
      text: path,
    };

    const { container } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );
    const copy = container.querySelector(".bubble-you .plain-text-copy");

    expect(copy?.textContent).toBe(path);
    expect(copy?.querySelectorAll("wbr").length).toBeGreaterThan(0);
    expect(copy?.innerHTML).toContain("grants.sql");
    expect(copy?.innerHTML).not.toContain("grants.<wbr>sql");
  });

  // Mirrors `build_delegation_wait_resume_prompt` in
  // `src/delegations/fan_in_prompt.rs`.
  const FAN_IN_TEXT = [
    "review-changes fan-in (round 5)",
    "",
    "Wait id: `delegation-wait-ccf50c30`",
    "Mode: `all`",
    "Parent session: `session-2940`",
    "",
    "Delegations:",
    "- `delegation-2096c8b0`: completed - Codex /review-code",
    "- `delegation-72daa061`: completed - Claude /review-code",
    "",
    "Results:",
    "### Codex /review-code",
    "No blocking defects found. The load-bearing needle in this haystack.",
  ].join("\n");

  it("collapses a delegation fan-in message by default and expands on toggle", () => {
    const message: TextMessage = {
      id: "message-fan-in",
      type: "text",
      author: "you",
      timestamp: "12:44",
      text: FAN_IN_TEXT,
    };

    const { container } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    // The title line is always visible; a "Delegation" chip labels it.
    expect(
      screen.getByText("review-changes fan-in (round 5)"),
    ).toBeInTheDocument();
    expect(screen.getByText("Delegation")).toBeInTheDocument();
    expect(container.querySelector(".message-meta-author")).toHaveTextContent(
      "Fan-in",
    );

    // Collapsed by default: the body is hidden.
    expect(screen.queryByText(/load-bearing needle/)).not.toBeInTheDocument();

    // Expanding reveals the body...
    fireEvent.click(
      screen.getByRole("button", { name: "Show delegation results" }),
    );
    expect(screen.getByText(/load-bearing needle/)).toBeInTheDocument();
    expect(
      screen.getByRole("button", {
        name: "Hide delegation results from bottom",
      }),
    ).toHaveTextContent("Hide");

    // ...and the compact bottom-right control collapses it again.
    fireEvent.click(
      screen.getByRole("button", {
        name: "Hide delegation results from bottom",
      }),
    );
    expect(screen.queryByText(/load-bearing needle/)).not.toBeInTheDocument();
  });

  it("keeps peer attribution for a fan-in-shaped message", () => {
    const message: TextMessage = {
      id: "message-peer-fan-in",
      type: "text",
      author: "you",
      timestamp: "12:45",
      text: FAN_IN_TEXT,
      source: { sessionId: "session-1976", name: "Codex reviewer" },
    };

    const { container } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    expect(container.querySelector(".message-meta-author")).toHaveTextContent(
      "Codex reviewer",
    );
    expect(screen.queryByText("Delegation")).not.toBeInTheDocument();
  });

  it("does not collapse an ordinary user prompt that merely mentions delegations", () => {
    const message: TextMessage = {
      id: "message-not-fan-in",
      type: "text",
      author: "you",
      timestamp: "12:45",
      text: "Please look at the Delegations: they seem off. The needle stays visible.",
    };

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    expect(screen.queryByText("Delegation")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Show delegation results" }),
    ).not.toBeInTheDocument();
    // The full prompt renders inline, uncollapsed.
    expect(screen.getByText(/The needle stays visible/)).toBeInTheDocument();
  });

  it("collapses successful command details by default and expands on toggle", () => {
    const message: CommandMessage = {
      id: "message-command-success",
      type: "command",
      author: "assistant",
      timestamp: "10:08",
      command: `/bin/zsh -lc "sed -n '1,40p' src/main.rs"`,
      output: "first line\nsecond line\n",
      status: "success",
    };

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    expect(screen.getByText(/sed -n '1,40p'/)).toBeInTheDocument();
    expect(
      screen.getByText("1 line in \u00b7 2 lines out"),
    ).toBeInTheDocument();
    expect(screen.queryByText("IN")).not.toBeInTheDocument();
    expect(screen.queryByText("OUT")).not.toBeInTheDocument();
    expect(screen.queryByText("first line")).not.toBeInTheDocument();

    fireEvent.click(
      screen.getByRole("button", { name: "Show command details" }),
    );

    expect(screen.getByText("IN")).toBeInTheDocument();
    expect(screen.getByText("OUT")).toBeInTheDocument();
    expect(screen.getByText(/first line/)).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Hide command details" }),
    ).toBeInTheDocument();
  });

  it("restores the previous command details state after search", () => {
    const message: CommandMessage = {
      id: "message-command-search",
      type: "command",
      author: "assistant",
      timestamp: "10:09",
      command: "npm test",
      output: "all tests passed\n",
      status: "success",
    };

    const commandCard = (searchQuery = "") => (
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        searchQuery={searchQuery}
      />
    );
    const { rerender } = render(commandCard());

    expect(screen.queryByText("IN")).not.toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Show command details" }),
    ).toBeInTheDocument();

    rerender(commandCard("tests passed"));

    expect(screen.getByText("IN")).toBeInTheDocument();
    expect(screen.getByText("OUT")).toBeInTheDocument();
    expect(
      screen.getByLabelText("search match: tests passed"),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: /command details/i }),
    ).not.toBeInTheDocument();

    rerender(commandCard());

    expect(screen.queryByText("IN")).not.toBeInTheDocument();
    fireEvent.click(
      screen.getByRole("button", { name: "Show command details" }),
    );
    expect(screen.getByText("all tests passed")).toBeVisible();

    rerender(commandCard("tests passed"));
    expect(screen.getByLabelText("search match: tests passed")).toBeVisible();
    rerender(commandCard());

    expect(screen.getByText("all tests passed")).toBeVisible();
    expect(
      screen.getByRole("button", { name: "Hide command details" }),
    ).toBeVisible();
  });

  it("keeps command details collapsed from running through success", () => {
    const runningMessage: CommandMessage = {
      id: "message-command-transition",
      type: "command",
      author: "assistant",
      timestamp: "10:10",
      command: "npm test",
      output: "running tests\n",
      status: "running",
    };

    const { rerender } = render(
      <MessageCard
        message={runningMessage}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    expect(screen.queryByText("IN")).not.toBeInTheDocument();
    expect(screen.queryByText("OUT")).not.toBeInTheDocument();
    expect(screen.queryByText(/running tests/)).not.toBeInTheDocument();
    expect(screen.getByText("1 line in \u00b7 1 line out")).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Show command details" }),
    ).toBeInTheDocument();

    rerender(
      <MessageCard
        message={{
          ...runningMessage,
          output: "all tests passed\n",
          status: "success",
        }}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    expect(screen.queryByText("IN")).not.toBeInTheDocument();
    expect(screen.queryByText("OUT")).not.toBeInTheDocument();
    expect(screen.getByText("1 line in \u00b7 1 line out")).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Show command details" }),
    ).toBeInTheDocument();
  });

  it.each([
    ["success", "all tests passed"],
    ["error", "failed assertion"],
  ] as const)(
    "preserves an explicit command expansion through %s",
    (status, output) => {
      const runningMessage: CommandMessage = {
        id: "message-command-manual-expansion",
        type: "command",
        author: "assistant",
        timestamp: "10:10",
        command: "npm test",
        output: "running tests\n",
        status: "running",
      };
      const { rerender } = render(
        <MessageCard
          message={runningMessage}
          onApprovalDecision={vi.fn()}
          onUserInputSubmit={vi.fn()}
        />,
      );

      fireEvent.click(
        screen.getByRole("button", { name: "Show command details" }),
      );
      expect(screen.getByText("IN")).toBeInTheDocument();
      expect(screen.getByText(/running tests/)).toBeInTheDocument();

      rerender(
        <MessageCard
          message={{ ...runningMessage, output, status }}
          onApprovalDecision={vi.fn()}
          onUserInputSubmit={vi.fn()}
        />,
      );

      expect(screen.getByText("IN")).toBeInTheDocument();
      expect(screen.getByText(output)).toBeVisible();
      expect(
        screen.getByRole("button", { name: "Hide command details" }),
      ).toBeInTheDocument();
    },
  );

  it("mounts a running command atomically without an entry-height shell", () => {
    const { container } = render(
      <MessageCard
        message={{
          id: "message-command-entry",
          type: "command",
          author: "assistant",
          timestamp: "10:10",
          command: "npm test",
          output: "running tests\n",
          status: "running",
        }}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    expect(container.querySelector(".command-card-entry-shell")).toBeNull();
    expect(container.querySelector(".command-card")).toBeInTheDocument();
    expect(screen.queryByText("IN")).not.toBeInTheDocument();
    expect(screen.queryByText("OUT")).not.toBeInTheDocument();
    expect(screen.getByText("1 line in \u00b7 1 line out")).toBeInTheDocument();
  });

  it("keeps failed command details collapsed until explicitly expanded", () => {
    const message: CommandMessage = {
      id: "message-command-error",
      type: "command",
      author: "assistant",
      timestamp: "10:09",
      command: "npm test",
      output: "failed assertion\n",
      status: "error",
    };

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    expect(screen.queryByText("IN")).not.toBeInTheDocument();
    expect(screen.queryByText("OUT")).not.toBeInTheDocument();
    expect(screen.queryByText(/failed assertion/)).not.toBeInTheDocument();
    expect(screen.getByText(/^error$/i)).toBeVisible();
    expect(
      screen.getByRole("button", { name: "Show command details" }),
    ).toBeInTheDocument();

    fireEvent.click(
      screen.getByRole("button", { name: "Show command details" }),
    );

    expect(screen.getByText("IN")).toBeInTheDocument();
    expect(screen.getByText("OUT")).toBeInTheDocument();
    expect(screen.getByText(/failed assertion/)).toBeInTheDocument();
  });

  it("does not expose marker menu button semantics outside the panel owner", () => {
    const message: TextMessage = {
      id: "message-standalone-assistant",
      type: "text",
      author: "assistant",
      timestamp: "10:02",
      text: "Standalone assistant card",
    };
    const { container } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    const meta = container.querySelector<HTMLElement>(
      ".message-meta-author-agent",
    );
    expect(meta).toBeTruthy();
    expect(meta).not.toHaveAttribute("role", "button");
    expect(meta).not.toHaveAttribute("tabindex");
    expect(meta).not.toHaveAttribute("aria-haspopup");
    expect(meta).not.toHaveAttribute("data-conversation-marker-menu-trigger");
  });

  it("renders delegation actions on parallel-agent cards", () => {
    const message: ParallelAgentsMessage = {
      id: "message-parallel-agents",
      type: "parallelAgents",
      author: "assistant",
      timestamp: "10:02",
      agents: [
        {
          id: "delegation-running",
          source: "delegation",
          title: "Review backend",
          status: "running",
          detail: "Checking Rust changes",
        },
        {
          id: "delegation-completed",
          source: "delegation",
          title: "Review frontend",
          status: "completed",
          detail: "No issues found",
        },
        {
          id: "delegation-initializing",
          source: "delegation",
          title: "Review docs",
          status: "initializing",
          detail: "Starting",
        },
        {
          id: "delegation-error",
          source: "delegation",
          title: "Review security",
          status: "error",
          detail: "Failed with findings",
        },
        {
          id: "toolu-task",
          source: "tool",
          title: "Claude task",
          status: "running",
          detail: "Not a TermAl delegation",
        },
      ],
    };
    const onOpenParallelAgentSession = vi.fn();
    const onInsertParallelAgentResult = vi.fn();
    const onCancelParallelAgent = vi.fn();

    render(
      <DeferredHeavyContentActivationProvider allowActivation={false}>
        <MessageCard
          message={message}
          onApprovalDecision={vi.fn()}
          onUserInputSubmit={vi.fn()}
          onOpenParallelAgentSession={onOpenParallelAgentSession}
          onInsertParallelAgentResult={onInsertParallelAgentResult}
          onCancelParallelAgent={onCancelParallelAgent}
        />
      </DeferredHeavyContentActivationProvider>,
    );

    const rows = screen.getAllByRole("listitem");
    fireEvent.click(
      within(rows[0]!).getByRole("button", { name: "Open session" }),
    );
    fireEvent.click(within(rows[0]!).getByRole("button", { name: "Cancel" }));
    fireEvent.click(
      within(rows[1]!).getByRole("button", { name: "Insert result" }),
    );
    fireEvent.click(within(rows[2]!).getByRole("button", { name: "Cancel" }));
    fireEvent.click(
      within(rows[3]!).getByRole("button", { name: "Insert result" }),
    );

    expect(onOpenParallelAgentSession).toHaveBeenCalledWith(
      "delegation-running",
    );
    expect(onCancelParallelAgent).toHaveBeenCalledWith("delegation-running");
    expect(onCancelParallelAgent).toHaveBeenCalledWith(
      "delegation-initializing",
    );
    expect(onInsertParallelAgentResult).toHaveBeenCalledWith(
      "delegation-completed",
    );
    expect(onInsertParallelAgentResult).toHaveBeenCalledWith(
      "delegation-error",
    );
    expect(onOpenParallelAgentSession).not.toHaveBeenCalledWith("toolu-task");
    expect(onCancelParallelAgent).not.toHaveBeenCalledWith("toolu-task");
    expect(onInsertParallelAgentResult).not.toHaveBeenCalledWith("toolu-task");
    expect(
      within(rows[0]!).queryByRole("button", { name: "Insert result" }),
    ).toBeNull();
    expect(
      within(rows[1]!).queryByRole("button", { name: "Cancel" }),
    ).toBeNull();
    expect(
      within(rows[2]!).queryByRole("button", { name: "Insert result" }),
    ).toBeNull();
    expect(
      within(rows[3]!).queryByRole("button", { name: "Cancel" }),
    ).toBeNull();
    expect(within(rows[4]!).queryByRole("button")).toBeNull();
  });

  it("keeps mixed-source parallel-agent rows distinct when ids collide", async () => {
    const consoleError = vi
      .spyOn(console, "error")
      .mockImplementation(() => {});
    const message: ParallelAgentsMessage = {
      id: "message-parallel-agents-same-id",
      type: "parallelAgents",
      author: "assistant",
      timestamp: "10:02",
      agents: [
        {
          id: "shared-agent-id",
          source: "tool",
          title: "Claude task",
          status: "running",
          detail: "Tool row",
        },
        {
          id: "shared-agent-id",
          source: "delegation",
          title: "Delegated review",
          status: "running",
          detail: "Delegation row",
        },
      ],
    };
    let resolveCancel!: () => void;
    const pendingCancel = new Promise<void>((resolve) => {
      resolveCancel = resolve;
    });
    const onCancelParallelAgent = vi.fn(() => pendingCancel);

    try {
      const { rerender } = render(
        <DeferredHeavyContentActivationProvider allowActivation={false}>
          <MessageCard
            message={message}
            onApprovalDecision={vi.fn()}
            onUserInputSubmit={vi.fn()}
            onCancelParallelAgent={onCancelParallelAgent}
          />
        </DeferredHeavyContentActivationProvider>,
      );

      const rows = screen.getAllByRole("listitem");
      expect(within(rows[0]!).queryByRole("button")).toBeNull();
      fireEvent.click(within(rows[1]!).getByRole("button", { name: "Cancel" }));
      fireEvent.click(within(rows[1]!).getByRole("button", { name: "Cancel" }));

      expect(onCancelParallelAgent).toHaveBeenCalledWith("shared-agent-id");
      expect(onCancelParallelAgent).toHaveBeenCalledTimes(1);
      expect(
        within(rows[1]!).getByRole("button", { name: "Cancel" }),
      ).toBeDisabled();

      rerender(
        <DeferredHeavyContentActivationProvider allowActivation={false}>
          <MessageCard
            message={{
              ...message,
              agents: message.agents.map((agent) => ({
                ...agent,
                detail: `${agent.detail ?? ""} after rerender`,
              })),
            }}
            onApprovalDecision={vi.fn()}
            onUserInputSubmit={vi.fn()}
            onCancelParallelAgent={onCancelParallelAgent}
          />
        </DeferredHeavyContentActivationProvider>,
      );

      const rerenderedRows = screen.getAllByRole("listitem");
      expect(rerenderedRows[0]).toHaveTextContent("Tool row after rerender");
      expect(within(rerenderedRows[0]!).queryByRole("button")).toBeNull();
      expect(
        within(rerenderedRows[1]!).getByRole("button", { name: "Cancel" }),
      ).toBeDisabled();
      expect(
        consoleError.mock.calls.some((call) =>
          call.some(
            (part) =>
              typeof part === "string" &&
              part.includes("Encountered two children with the same key"),
          ),
        ),
      ).toBe(false);

      await act(async () => {
        resolveCancel();
        await pendingCancel;
      });

      expect(
        within(rerenderedRows[1]!).getByRole("button", { name: "Cancel" }),
      ).not.toBeDisabled();
    } finally {
      consoleError.mockRestore();
    }
  });

  it("disables parallel-agent actions while an action is pending", async () => {
    const message: ParallelAgentsMessage = {
      id: "message-parallel-agents-pending",
      type: "parallelAgents",
      author: "assistant",
      timestamp: "10:02",
      agents: [
        {
          id: "delegation-running",
          source: "delegation",
          title: "Review backend",
          status: "running",
          detail: "Checking Rust changes",
        },
      ],
    };
    let resolveAction!: () => void;
    const pendingAction = new Promise<void>((resolve) => {
      resolveAction = resolve;
    });
    const onCancelParallelAgent = vi.fn(() => pendingAction);

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        onCancelParallelAgent={onCancelParallelAgent}
      />,
    );

    const cancelButton = screen.getByRole("button", { name: "Cancel" });
    expect(screen.queryByRole("button", { name: "Open session" })).toBeNull();
    fireEvent.click(cancelButton);
    fireEvent.click(cancelButton);

    expect(cancelButton).toBeDisabled();
    expect(onCancelParallelAgent).toHaveBeenCalledTimes(1);

    await act(async () => {
      resolveAction();
      await pendingAction;
    });

    expect(cancelButton).not.toBeDisabled();
  });

  it("disables only the open-session parallel-agent action while pending", async () => {
    const message: ParallelAgentsMessage = {
      id: "message-parallel-agents-open-pending",
      type: "parallelAgents",
      author: "assistant",
      timestamp: "10:02",
      agents: [
        {
          id: "delegation-running",
          source: "delegation",
          title: "Review backend",
          status: "running",
          detail: "Checking Rust changes",
        },
      ],
    };
    let resolveAction!: () => void;
    const pendingAction = new Promise<void>((resolve) => {
      resolveAction = resolve;
    });
    const onOpenParallelAgentSession = vi.fn(() => pendingAction);
    const onCancelParallelAgent = vi.fn();

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        onOpenParallelAgentSession={onOpenParallelAgentSession}
        onCancelParallelAgent={onCancelParallelAgent}
      />,
    );

    const openButton = screen.getByRole("button", { name: "Open session" });
    const cancelButton = screen.getByRole("button", { name: "Cancel" });
    fireEvent.click(openButton);
    fireEvent.click(openButton);

    expect(onOpenParallelAgentSession).toHaveBeenCalledTimes(1);
    expect(openButton).toBeDisabled();
    expect(openButton).toHaveAttribute("aria-busy", "true");
    expect(cancelButton).not.toBeDisabled();

    fireEvent.click(cancelButton);
    expect(onCancelParallelAgent).toHaveBeenCalledWith("delegation-running");

    await act(async () => {
      resolveAction();
      await pendingAction;
    });

    expect(openButton).not.toBeDisabled();
  });

  it("disables only the insert-result parallel-agent action while pending", async () => {
    const message: ParallelAgentsMessage = {
      id: "message-parallel-agents-insert-pending",
      type: "parallelAgents",
      author: "assistant",
      timestamp: "10:02",
      agents: [
        {
          id: "delegation-completed",
          source: "delegation",
          title: "Review frontend",
          status: "completed",
          detail: "No issues found",
        },
        {
          id: "delegation-running",
          source: "delegation",
          title: "Review backend",
          status: "running",
          detail: "Checking Rust changes",
        },
      ],
    };
    let resolveAction!: () => void;
    const pendingAction = new Promise<void>((resolve) => {
      resolveAction = resolve;
    });
    const onInsertParallelAgentResult = vi.fn(() => pendingAction);
    const onCancelParallelAgent = vi.fn();

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        onInsertParallelAgentResult={onInsertParallelAgentResult}
        onCancelParallelAgent={onCancelParallelAgent}
      />,
    );

    const rows = screen.getAllByRole("listitem");
    const insertButton = within(rows[0]!).getByRole("button", {
      name: "Insert result",
    });
    const cancelButton = within(rows[1]!).getByRole("button", {
      name: "Cancel",
    });
    fireEvent.click(insertButton);
    fireEvent.click(insertButton);

    expect(onInsertParallelAgentResult).toHaveBeenCalledTimes(1);
    expect(insertButton).toBeDisabled();
    expect(insertButton).toHaveAttribute("aria-busy", "true");
    expect(cancelButton).not.toBeDisabled();

    fireEvent.click(cancelButton);
    expect(onCancelParallelAgent).toHaveBeenCalledWith("delegation-running");

    await act(async () => {
      resolveAction();
      await pendingAction;
    });

    expect(insertButton).not.toBeDisabled();
  });

  it("keeps parallel-agent pending state scoped per action", async () => {
    const message: ParallelAgentsMessage = {
      id: "message-parallel-agents-pending-scoped",
      type: "parallelAgents",
      author: "assistant",
      timestamp: "10:02",
      agents: [
        {
          id: "delegation-one",
          source: "delegation",
          title: "Review backend",
          status: "running",
          detail: "Checking Rust changes",
        },
        {
          id: "delegation-two",
          source: "delegation",
          title: "Review frontend",
          status: "running",
          detail: "Checking UI changes",
        },
      ],
    };
    let resolveAction!: () => void;
    const pendingAction = new Promise<void>((resolve) => {
      resolveAction = resolve;
    });
    const onOpenParallelAgentSession = vi.fn();
    const onCancelParallelAgent = vi.fn(() => pendingAction);

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        onOpenParallelAgentSession={onOpenParallelAgentSession}
        onCancelParallelAgent={onCancelParallelAgent}
      />,
    );

    const rows = screen.getAllByRole("listitem");
    const firstOpenButton = within(rows[0]!).getByRole("button", {
      name: "Open session",
    });
    const firstCancelButton = within(rows[0]!).getByRole("button", {
      name: "Cancel",
    });
    const secondCancelButton = within(rows[1]!).getByRole("button", {
      name: "Cancel",
    });

    fireEvent.click(firstCancelButton);
    fireEvent.click(firstCancelButton);

    expect(onCancelParallelAgent).toHaveBeenCalledTimes(1);
    expect(firstCancelButton).toBeDisabled();
    expect(firstCancelButton).toHaveAttribute("aria-busy", "true");
    expect(firstOpenButton).not.toBeDisabled();
    expect(secondCancelButton).not.toBeDisabled();

    fireEvent.click(secondCancelButton);

    expect(onCancelParallelAgent).toHaveBeenCalledTimes(2);

    await act(async () => {
      resolveAction();
      await pendingAction;
    });

    expect(firstCancelButton).not.toBeDisabled();
    expect(secondCancelButton).not.toBeDisabled();
  });

  it("clears pending parallel-agent actions after StrictMode effect replay", async () => {
    const message: ParallelAgentsMessage = {
      id: "message-parallel-agents-strict-mode",
      type: "parallelAgents",
      author: "assistant",
      timestamp: "10:02",
      agents: [
        {
          id: "delegation-running",
          source: "delegation",
          title: "Review backend",
          status: "running",
          detail: "Checking Rust changes",
        },
      ],
    };
    let resolveAction!: () => void;
    const pendingAction = new Promise<void>((resolve) => {
      resolveAction = resolve;
    });
    const onCancelParallelAgent = vi.fn(() => pendingAction);

    render(
      <StrictMode>
        <MessageCard
          message={message}
          onApprovalDecision={vi.fn()}
          onUserInputSubmit={vi.fn()}
          onCancelParallelAgent={onCancelParallelAgent}
        />
      </StrictMode>,
    );

    const cancelButton = screen.getByRole("button", { name: "Cancel" });
    fireEvent.click(cancelButton);

    expect(cancelButton).toBeDisabled();

    await act(async () => {
      resolveAction();
      await pendingAction;
    });

    expect(cancelButton).not.toBeDisabled();
  });

  it("does not update pending parallel-agent actions after unmount", async () => {
    const consoleError = vi
      .spyOn(console, "error")
      .mockImplementation(() => {});
    const message: ParallelAgentsMessage = {
      id: "message-parallel-agents-unmount-pending",
      type: "parallelAgents",
      author: "assistant",
      timestamp: "10:02",
      agents: [
        {
          id: "delegation-running",
          source: "delegation",
          title: "Review backend",
          status: "running",
          detail: "Checking Rust changes",
        },
      ],
    };
    let resolveAction!: () => void;
    const pendingAction = new Promise<void>((resolve) => {
      resolveAction = resolve;
    });
    const onCancelParallelAgent = vi.fn(() => pendingAction);

    try {
      const { unmount } = render(
        <MessageCard
          message={message}
          onApprovalDecision={vi.fn()}
          onUserInputSubmit={vi.fn()}
          onCancelParallelAgent={onCancelParallelAgent}
        />,
      );

      const cancelButton = screen.getByRole("button", { name: "Cancel" });
      fireEvent.click(cancelButton);
      expect(cancelButton).toBeDisabled();

      unmount();
      await act(async () => {
        resolveAction();
        await pendingAction;
        await Promise.resolve();
      });

      expect(consoleError).not.toHaveBeenCalled();
    } finally {
      consoleError.mockRestore();
    }
  });

  it("clears pending parallel-agent actions when an action rejects", async () => {
    const message: ParallelAgentsMessage = {
      id: "message-parallel-agents-rejected-action",
      type: "parallelAgents",
      author: "assistant",
      timestamp: "10:02",
      agents: [
        {
          id: "delegation-running",
          source: "delegation",
          title: "Review backend",
          status: "running",
          detail: "Checking Rust changes",
        },
      ],
    };
    let rejectAction!: (error: Error) => void;
    const rejectedAction = new Promise<void>((_, reject) => {
      rejectAction = reject;
    });
    const onCancelParallelAgent = vi.fn(() => rejectedAction);
    const unhandledRejections: unknown[] = [];
    const handleUnhandledRejection = (event: PromiseRejectionEvent) => {
      unhandledRejections.push(event.reason);
      event.preventDefault();
    };

    window.addEventListener("unhandledrejection", handleUnhandledRejection);
    try {
      render(
        <MessageCard
          message={message}
          onApprovalDecision={vi.fn()}
          onUserInputSubmit={vi.fn()}
          onCancelParallelAgent={onCancelParallelAgent}
        />,
      );

      const cancelButton = screen.getByRole("button", { name: "Cancel" });
      fireEvent.click(cancelButton);

      expect(cancelButton).toBeDisabled();

      await act(async () => {
        rejectAction(new Error("cancel failed"));
        await rejectedAction.catch(() => undefined);
        await Promise.resolve();
      });

      expect(cancelButton).not.toBeDisabled();
      expect(onCancelParallelAgent).toHaveBeenCalledTimes(1);
      expect(unhandledRejections).toEqual([]);
    } finally {
      window.removeEventListener(
        "unhandledrejection",
        handleUnhandledRejection,
      );
    }
  });

  it("rerenders parallel-agent callbacks when only action handlers change", () => {
    const message: ParallelAgentsMessage = {
      id: "message-parallel-agents-callbacks",
      type: "parallelAgents",
      author: "assistant",
      timestamp: "10:02",
      agents: [
        {
          id: "delegation-running",
          source: "delegation",
          title: "Review backend",
          status: "running",
          detail: "Checking Rust changes",
        },
        {
          id: "delegation-completed",
          source: "delegation",
          title: "Review frontend",
          status: "completed",
          detail: "No issues found",
        },
      ],
    };
    const firstOpen = vi.fn();
    const firstInsert = vi.fn();
    const firstCancel = vi.fn();
    const secondOpen = vi.fn();
    const secondInsert = vi.fn();
    const secondCancel = vi.fn();
    const baseProps = {
      message,
      onApprovalDecision: vi.fn(),
      onUserInputSubmit: vi.fn(),
    };

    const { rerender } = render(
      <MessageCard
        {...baseProps}
        onOpenParallelAgentSession={firstOpen}
        onInsertParallelAgentResult={firstInsert}
        onCancelParallelAgent={firstCancel}
      />,
    );
    rerender(
      <MessageCard
        {...baseProps}
        onOpenParallelAgentSession={secondOpen}
        onInsertParallelAgentResult={secondInsert}
        onCancelParallelAgent={secondCancel}
      />,
    );

    const rows = screen.getAllByRole("listitem");
    fireEvent.click(
      within(rows[0]!).getByRole("button", { name: "Open session" }),
    );
    fireEvent.click(within(rows[0]!).getByRole("button", { name: "Cancel" }));
    fireEvent.click(
      within(rows[1]!).getByRole("button", { name: "Insert result" }),
    );

    expect(firstOpen).not.toHaveBeenCalled();
    expect(firstInsert).not.toHaveBeenCalled();
    expect(firstCancel).not.toHaveBeenCalled();
    expect(secondOpen).toHaveBeenCalledWith("delegation-running");
    expect(secondCancel).toHaveBeenCalledWith("delegation-running");
    expect(secondInsert).toHaveBeenCalledWith("delegation-completed");
  });

  it("does not render delegation actions for malformed parallel-agent rows without source", () => {
    // Bypass the required wire type to simulate an invalid backend payload from
    // a pre-source producer. The supported non-delegation case is covered by
    // the `source: "tool"` row in the main parallel-agent action test.
    const message = {
      id: "message-parallel-agents-missing-source",
      type: "parallelAgents",
      author: "assistant",
      timestamp: "10:02",
      agents: [
        {
          id: "delegation-running",
          title: "Review backend",
          status: "running",
          detail: "Checking Rust changes",
        },
      ],
    } as unknown as ParallelAgentsMessage;
    const onOpenParallelAgentSession = vi.fn();
    const onInsertParallelAgentResult = vi.fn();
    const onCancelParallelAgent = vi.fn();

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        onOpenParallelAgentSession={onOpenParallelAgentSession}
        onInsertParallelAgentResult={onInsertParallelAgentResult}
        onCancelParallelAgent={onCancelParallelAgent}
      />,
    );

    expect(screen.queryByRole("button")).toBeNull();
    expect(onOpenParallelAgentSession).not.toHaveBeenCalled();
    expect(onInsertParallelAgentResult).not.toHaveBeenCalled();
    expect(onCancelParallelAgent).not.toHaveBeenCalled();
  });

  it("hides delegation actions when parallel-agent actions are disabled", () => {
    const message: ParallelAgentsMessage = {
      id: "message-parallel-agents-actions-disabled",
      type: "parallelAgents",
      author: "assistant",
      timestamp: "10:02",
      agents: [
        {
          id: "delegation-running",
          source: "delegation",
          title: "Review backend",
          status: "running",
          detail: "Checking Rust changes",
        },
        {
          id: "delegation-completed",
          source: "delegation",
          title: "Review frontend",
          status: "completed",
          detail: "No issues found",
        },
      ],
    };
    const onOpenParallelAgentSession = vi.fn();
    const onInsertParallelAgentResult = vi.fn();
    const onCancelParallelAgent = vi.fn();

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        onOpenParallelAgentSession={onOpenParallelAgentSession}
        onInsertParallelAgentResult={onInsertParallelAgentResult}
        onCancelParallelAgent={onCancelParallelAgent}
        parallelAgentActionsEnabled={false}
      />,
    );

    expect(screen.queryByRole("button", { name: "Open session" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Insert result" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Cancel" })).toBeNull();
    expect(onOpenParallelAgentSession).not.toHaveBeenCalled();
    expect(onInsertParallelAgentResult).not.toHaveBeenCalled();
    expect(onCancelParallelAgent).not.toHaveBeenCalled();
  });

  it("renders thinking content with markdown formatting", async () => {
    const message: ThinkingMessage = {
      id: "message-3",
      type: "thinking",
      author: "assistant",
      timestamp: "10:02",
      title: "Thinking",
      lines: [
        "## Summary of Changes",
        "1. Added markdown rendering",
        "- Preserved list formatting",
      ],
    };

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    expect(
      await screen.findByRole("heading", { name: "Summary of Changes" }),
    ).toBeInTheDocument();
    expect(screen.getByText("Added markdown rendering")).toBeInTheDocument();
    expect(screen.getByText("Preserved list formatting")).toBeInTheDocument();
  });

  it("renders markdown for active streaming assistant text that contains markdown structure", async () => {
    const message: TextMessage = {
      id: "message-streaming",
      type: "text",
      author: "assistant",
      timestamp: "10:02",
      text: "## Summary of Changes\n- Render markdown while streaming\n\nUse `code` and **bold**.",
    };

    const { container } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        isStreamingAssistantTextMessage
      />,
    );

    expect(
      await screen.findByRole("heading", { name: "Summary of Changes" }),
    ).toBeInTheDocument();
    expect(
      screen.getByText("Render markdown while streaming"),
    ).toBeInTheDocument();
    expect(screen.getByText("code").tagName).toBe("CODE");
    expect(screen.getByText("bold").tagName).toBe("STRONG");
    expect(container.querySelector(".plain-text-copy")).toBeNull();
    expect(
      container.querySelector(".deferred-markdown-placeholder"),
    ).toBeNull();
  });

  it("keeps incremental streaming bug-count markdown as a list", () => {
    const baseMessage: TextMessage = {
      id: "message-streaming-bug-count",
      type: "text",
      author: "assistant",
      timestamp: "10:02",
      text: "Active bug in `docs/bugs.md`:\n\n- High",
    };

    const { container, rerender } = render(
      <MessageCard
        message={baseMessage}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        isStreamingAssistantTextMessage
      />,
    );

    rerender(
      <MessageCard
        message={{
          ...baseMessage,
          text: [
            "Active bug in `docs/bugs.md`:",
            "",
            "- High: 2",
            "- Medium: 24",
            "- Low: 35",
            "- Note: 2",
            "- Total: 63",
          ].join("\n"),
        }}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        isStreamingAssistantTextMessage
      />,
    );

    expect(container.querySelector(".plain-text-copy")).toBeNull();
    expect(screen.getByText("docs/bugs.md").tagName).toBe("CODE");
    expect(screen.getByRole("list")).toBeInTheDocument();
    expect(screen.getAllByRole("listitem")).toHaveLength(5);
    expect(screen.getByText("High: 2")).toBeInTheDocument();
    expect(screen.getByText("Medium: 24")).toBeInTheDocument();
    expect(screen.getByText("Low: 35")).toBeInTheDocument();
    expect(screen.getByText("Note: 2")).toBeInTheDocument();
    expect(screen.getByText("Total: 63")).toBeInTheDocument();
  });

  it("routes tilde-fenced streaming assistant text through the pending markdown placeholder", () => {
    const message: TextMessage = {
      id: "message-streaming-tilde-fence",
      type: "text",
      author: "assistant",
      timestamp: "10:02",
      text: "~~~ts\nconst answer = 42;",
    };

    const { container } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        isStreamingAssistantTextMessage
      />,
    );

    const pendingFragment = container.querySelector(
      ".markdown-streaming-fragment",
    );
    expect(pendingFragment).not.toBeNull();
    expect(pendingFragment).toHaveTextContent("~~~ts");
    expect(pendingFragment).toHaveTextContent("const answer = 42;");
    expect(container.querySelector(".plain-text-copy")).toBeNull();
  });

  it("routes active streaming pipe tables through the pending markdown placeholder", () => {
    const message: TextMessage = {
      id: "message-streaming-table",
      type: "text",
      author: "assistant",
      timestamp: "10:02",
      text: [
        "Tracked Project Total",
        "",
        "| Group | Files | Lines | Size |",
        "| --- | ---: | ---: | ---: |",
        "| Backend | 107 | 87,395 | 3.19 MiB |",
      ].join("\n"),
    };

    const { container } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        isStreamingAssistantTextMessage
      />,
    );

    expect(container.querySelector(".plain-text-copy")).toBeNull();
    expect(container.querySelector(".markdown-table-scroll")).toBeNull();
    expect(
      container.querySelector(".markdown-copy")?.querySelector("p")
        ?.textContent,
    ).toBe("Tracked Project Total");
    expect(
      container.querySelector(".markdown-streaming-fragment")?.textContent,
    ).toBe(
      [
        "| Group | Files | Lines | Size |",
        "| --- | ---: | ---: | ---: |",
        "| Backend | 107 | 87,395 | 3.19 MiB |",
      ].join("\n"),
    );
  });

  it("preserves settled prefix DOM nodes when active streaming markdown settles", () => {
    const message: TextMessage = {
      id: "message-streaming-table-settles",
      type: "text",
      author: "assistant",
      timestamp: "10:02",
      text: [
        "Tracked Project Total",
        "",
        "| Group | Files | Lines | Size |",
        "| --- | ---: | ---: | ---: |",
        "| Backend | 107 | 87,395 | 3.19 MiB |",
        "",
      ].join("\n"),
    };

    const { container, rerender } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        isStreamingAssistantTextMessage
      />,
    );
    const settledParagraph = container.querySelector(".markdown-copy p");
    expect(settledParagraph).not.toBeNull();
    expect(settledParagraph?.textContent).toBe("Tracked Project Total");
    expect(
      container.querySelector(".markdown-streaming-fragment"),
    ).not.toBeNull();

    rerender(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    expect(container.contains(settledParagraph)).toBe(true);
    expect(container.querySelector(".markdown-copy p")).toBe(settledParagraph);
    expect(
      container.querySelector(".markdown-table-scroll table"),
    ).not.toBeNull();
    expect(container.querySelector(".markdown-streaming-fragment")).toBeNull();
  });

  it("routes active streaming standalone display math through the pending markdown placeholder", () => {
    const message: TextMessage = {
      id: "message-streaming-display-math",
      type: "text",
      author: "assistant",
      timestamp: "10:02",
      text: "Equation:\n\n$$\n\\sum_{i=1}^n i",
    };

    const { container } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        isStreamingAssistantTextMessage
      />,
    );

    expect(container.querySelector(".plain-text-copy")).toBeNull();
    expect(container.querySelector(".math.math-display")).toBeNull();
    expect(
      container.querySelector(".markdown-copy")?.querySelector("p")
        ?.textContent,
    ).toBe("Equation:");
    expect(
      container.querySelector(".markdown-streaming-fragment")?.textContent,
    ).toBe("$$\n\\sum_{i=1}^n i");
  });

  it("renders streaming assistant prose without markdown through the unified Markdown pipeline", () => {
    // Earlier revisions used a bare-`<p>` fast path for streaming assistant
    // text that had not yet accrued Markdown structure. That fast path has
    // been removed so the
    // rendered React subtree stays stable across the moment when the
    // first `**`, `# `, `- `, etc. arrives mid-stream — preventing the
    // visible flicker of unmounting the shell `<p>` and mounting the
    // full Markdown subtree at the same JSX position. Plain prose now
    // renders through `<MarkdownContent>` (which itself produces a
    // `<p>` for prose), so the assistant's text appears inside the
    // canonical `.markdown-copy` wrapper instead of a separate
    // `.plain-text-copy` element.
    const message: TextMessage = {
      id: "message-streaming-plain",
      type: "text",
      author: "assistant",
      timestamp: "10:02",
      text: "Checking the workspace and waiting for the next chunk of output.",
    };

    const { container } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        isStreamingAssistantTextMessage
      />,
    );

    const markdownCopy = container.querySelector(".markdown-copy");
    expect(markdownCopy).not.toBeNull();
    expect(markdownCopy?.querySelector("p")?.textContent).toBe(
      "Checking the workspace and waiting for the next chunk of output.",
    );
    // Confirm the bare-`<p>` shell is gone: no `.plain-text-copy` is
    // emitted for an assistant message whose body is plain prose.
    expect(
      container.querySelector("article.bubble-assistant .plain-text-copy"),
    ).toBeNull();
  });

  it("keeps full markdown rendering for settled assistant text", async () => {
    const message: TextMessage = {
      id: "message-settled",
      type: "text",
      author: "assistant",
      timestamp: "10:02",
      text: "## Summary of Changes\n- Render markdown after the turn settles",
    };

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    expect(
      await screen.findByRole("heading", { name: "Summary of Changes" }),
    ).toBeInTheDocument();
    expect(
      screen.getByText("Render markdown after the turn settles"),
    ).toBeInTheDocument();
  });

  it("keeps heavy markdown deferred when activation is disabled", () => {
    const message: TextMessage = {
      id: "message-heavy-deferred",
      type: "text",
      author: "assistant",
      timestamp: "10:02",
      text: [
        "# Deferred heading",
        ...Array.from({ length: 28 }, (_, index) => `Line ${index + 1}`),
      ].join("\n"),
    };

    const { container } = render(
      <DeferredHeavyContentActivationProvider allowActivation={false}>
        <MessageCard
          message={message}
          onApprovalDecision={vi.fn()}
          onUserInputSubmit={vi.fn()}
        />
      </DeferredHeavyContentActivationProvider>,
    );

    expect(
      screen.queryByRole("heading", { name: "Deferred heading" }),
    ).not.toBeInTheDocument();
    expect(
      container.querySelector(".deferred-markdown-placeholder"),
    ).toBeInTheDocument();
  });

  it("renders near-viewport heavy markdown before the next animation frame", () => {
    const message: TextMessage = {
      id: "message-heavy-near-viewport",
      type: "text",
      author: "assistant",
      timestamp: "10:02",
      text: [
        "# Near heading",
        ...Array.from({ length: 28 }, (_, index) => `Line ${index + 1}`),
      ].join("\n"),
    };
    const requestAnimationFrameSpy = vi
      .spyOn(window, "requestAnimationFrame")
      .mockImplementation(() => 1);
    const cancelAnimationFrameSpy = vi
      .spyOn(window, "cancelAnimationFrame")
      .mockImplementation(() => undefined);

    try {
      // jsdom returns zeroed layout boxes, so this mounts as already near the
      // render viewport; a blocked rAF proves activation happened pre-frame.
      const { container } = render(
        <MessageCard
          message={message}
          onApprovalDecision={vi.fn()}
          onUserInputSubmit={vi.fn()}
        />,
      );

      expect(
        screen.getByRole("heading", { name: "Near heading" }),
      ).toBeInTheDocument();
      expect(
        container.querySelector(".deferred-markdown-placeholder"),
      ).not.toBeInTheDocument();
    } finally {
      requestAnimationFrameSpy.mockRestore();
      cancelAnimationFrameSpy.mockRestore();
    }
  });

  it("renders near-viewport heavy markdown before the next animation frame when activation resumes", () => {
    const message: TextMessage = {
      id: "message-heavy-resumed-near-viewport",
      type: "text",
      author: "assistant",
      timestamp: "10:02",
      text: [
        "# Resumed heading",
        ...Array.from({ length: 28 }, (_, index) => `Line ${index + 1}`),
      ].join("\n"),
    };
    const requestAnimationFrameSpy = vi
      .spyOn(window, "requestAnimationFrame")
      .mockImplementation(() => 1);
    const cancelAnimationFrameSpy = vi
      .spyOn(window, "cancelAnimationFrame")
      .mockImplementation(() => undefined);

    try {
      const { container, rerender } = render(
        <DeferredHeavyContentActivationProvider allowActivation={false}>
          <MessageCard
            message={message}
            onApprovalDecision={vi.fn()}
            onUserInputSubmit={vi.fn()}
          />
        </DeferredHeavyContentActivationProvider>,
      );

      expect(
        screen.queryByRole("heading", { name: "Resumed heading" }),
      ).not.toBeInTheDocument();
      expect(
        container.querySelector(".deferred-markdown-placeholder"),
      ).toBeInTheDocument();

      // jsdom returns zeroed layout boxes, so lifting the provider gate should
      // activate the near-viewport branch without waiting for rAF.
      rerender(
        <DeferredHeavyContentActivationProvider allowActivation>
          <MessageCard
            message={message}
            onApprovalDecision={vi.fn()}
            onUserInputSubmit={vi.fn()}
          />
        </DeferredHeavyContentActivationProvider>,
      );

      expect(
        screen.getByRole("heading", { name: "Resumed heading" }),
      ).toBeInTheDocument();
      expect(
        container.querySelector(".deferred-markdown-placeholder"),
      ).not.toBeInTheDocument();
    } finally {
      requestAnimationFrameSpy.mockRestore();
      cancelAnimationFrameSpy.mockRestore();
    }
  });

  it("bypasses heavy markdown deferral while assistant text is streaming", async () => {
    const message: TextMessage = {
      id: "message-heavy-streaming",
      type: "text",
      author: "assistant",
      timestamp: "10:02",
      text: [
        "# Streaming heading",
        ...Array.from({ length: 28 }, (_, index) => `Line ${index + 1}`),
      ].join("\n"),
    };

    const { container } = render(
      <DeferredHeavyContentActivationProvider allowActivation={false}>
        <MessageCard
          message={message}
          onApprovalDecision={vi.fn()}
          onUserInputSubmit={vi.fn()}
          isStreamingAssistantTextMessage
        />
      </DeferredHeavyContentActivationProvider>,
    );

    expect(
      await screen.findByRole("heading", { name: "Streaming heading" }),
    ).toBeInTheDocument();
    expect(
      container.querySelector(".deferred-markdown-placeholder"),
    ).toBeNull();
  });

  it("keeps heavy markdown deferred while the message stack suspends activation", async () => {
    const message: TextMessage = {
      id: "message-heavy-scroll-suspended",
      type: "text",
      author: "assistant",
      timestamp: "10:02",
      text: [
        "# Deferred heading",
        ...Array.from({ length: 28 }, (_, index) => `Line ${index + 1}`),
      ].join("\n"),
    };

    const { container } = render(
      <div
        className="message-stack"
        {...{ [DEFERRED_RENDER_SUSPENDED_ATTRIBUTE]: "true" }}
      >
        <MessageCard
          message={message}
          onApprovalDecision={vi.fn()}
          onUserInputSubmit={vi.fn()}
        />
      </div>,
    );

    expect(
      screen.queryByRole("heading", { name: "Deferred heading" }),
    ).not.toBeInTheDocument();
    expect(
      container.querySelector(".deferred-markdown-placeholder"),
    ).toBeInTheDocument();

    const root = container.querySelector(".message-stack");
    expect(root).not.toBeNull();
    root!.removeAttribute(DEFERRED_RENDER_SUSPENDED_ATTRIBUTE);
    root!.dispatchEvent(new Event(DEFERRED_RENDER_RESUME_EVENT));

    expect(
      await screen.findByRole("heading", { name: "Deferred heading" }),
    ).toBeInTheDocument();
  });

  it("activates far heavy markdown from intersection through rAF after suspension lifts", () => {
    const message: TextMessage = {
      id: "message-heavy-intersection-raf",
      type: "text",
      author: "assistant",
      timestamp: "10:02",
      text: [
        "# Observer heading",
        ...Array.from({ length: 28 }, (_, index) => `Line ${index + 1}`),
      ].join("\n"),
    };
    let intersectionCallback: IntersectionObserverCallback | null = null;
    const observe = vi.fn();
    const disconnect = vi.fn();
    const intersectionObserverMock = vi.fn(function IntersectionObserverMock(
      this: IntersectionObserver,
      callback: IntersectionObserverCallback,
    ) {
      intersectionCallback = callback;
      Object.assign(this, {
        observe,
        disconnect,
        unobserve: vi.fn(),
        takeRecords: vi.fn(() => []),
      });
    });
    let animationFrameCallback: FrameRequestCallback | null = null;
    const requestAnimationFrameSpy = vi
      .spyOn(window, "requestAnimationFrame")
      .mockImplementation((callback) => {
        animationFrameCallback = callback;
        return 1;
      });
    const getBoundingClientRectSpy = vi
      .spyOn(HTMLElement.prototype, "getBoundingClientRect")
      .mockImplementation(function getBoundingClientRectMock(
        this: HTMLElement,
      ) {
        if (this.classList.contains("message-stack")) {
          return {
            top: 0,
            bottom: 100,
            left: 0,
            right: 100,
            width: 100,
            height: 100,
            x: 0,
            y: 0,
            toJSON: () => ({}),
          } as DOMRect;
        }
        if (this.classList.contains("deferred-heavy-content")) {
          return {
            top: 3000,
            bottom: 3100,
            left: 0,
            right: 100,
            width: 100,
            height: 100,
            x: 0,
            y: 3000,
            toJSON: () => ({}),
          } as DOMRect;
        }
        return {
          top: 0,
          bottom: 0,
          left: 0,
          right: 0,
          width: 0,
          height: 0,
          x: 0,
          y: 0,
          toJSON: () => ({}),
        } as DOMRect;
      });
    const originalIntersectionObserver = window.IntersectionObserver;
    window.IntersectionObserver =
      intersectionObserverMock as unknown as typeof IntersectionObserver;

    try {
      const { container, unmount } = render(
        <div
          className="message-stack"
          {...{ [DEFERRED_RENDER_SUSPENDED_ATTRIBUTE]: "true" }}
        >
          <MessageCard
            message={message}
            onApprovalDecision={vi.fn()}
            onUserInputSubmit={vi.fn()}
          />
        </div>,
      );

      expect(observe).toHaveBeenCalledTimes(1);
      expect(
        screen.queryByRole("heading", { name: "Observer heading" }),
      ).not.toBeInTheDocument();
      expect(
        container.querySelector(".deferred-markdown-placeholder"),
      ).toBeInTheDocument();

      act(() => {
        intersectionCallback?.(
          [
            {
              isIntersecting: true,
              intersectionRatio: 1,
            } as IntersectionObserverEntry,
          ],
          {} as IntersectionObserver,
        );
      });

      expect(requestAnimationFrameSpy).not.toHaveBeenCalled();
      expect(
        container.querySelector(".deferred-markdown-placeholder"),
      ).toBeInTheDocument();

      const root = container.querySelector(".message-stack");
      expect(root).not.toBeNull();
      root!.removeAttribute(DEFERRED_RENDER_SUSPENDED_ATTRIBUTE);

      act(() => {
        intersectionCallback?.(
          [
            {
              isIntersecting: true,
              intersectionRatio: 1,
            } as IntersectionObserverEntry,
          ],
          {} as IntersectionObserver,
        );
      });

      expect(requestAnimationFrameSpy).toHaveBeenCalledTimes(1);
      expect(
        screen.queryByRole("heading", { name: "Observer heading" }),
      ).not.toBeInTheDocument();

      root!.setAttribute(DEFERRED_RENDER_SUSPENDED_ATTRIBUTE, "true");
      act(() => {
        animationFrameCallback?.(0);
      });

      expect(
        screen.queryByRole("heading", { name: "Observer heading" }),
      ).not.toBeInTheDocument();
      expect(
        container.querySelector(".deferred-markdown-placeholder"),
      ).toBeInTheDocument();

      root!.removeAttribute(DEFERRED_RENDER_SUSPENDED_ATTRIBUTE);
      act(() => {
        intersectionCallback?.(
          [
            {
              isIntersecting: true,
              intersectionRatio: 1,
            } as IntersectionObserverEntry,
          ],
          {} as IntersectionObserver,
        );
      });

      expect(requestAnimationFrameSpy).toHaveBeenCalledTimes(2);
      act(() => {
        animationFrameCallback?.(0);
      });

      expect(
        screen.getByRole("heading", { name: "Observer heading" }),
      ).toBeInTheDocument();
      expect(
        container.querySelector(".deferred-markdown-placeholder"),
      ).not.toBeInTheDocument();
      unmount();
      expect(disconnect).toHaveBeenCalledTimes(1);
    } finally {
      window.IntersectionObserver = originalIntersectionObserver;
      requestAnimationFrameSpy.mockRestore();
      getBoundingClientRectSpy.mockRestore();
    }
  });

  it("keeps immediate heavy assistant markdown mounted when scrolling disables immediate preference", async () => {
    const message: TextMessage = {
      id: "message-heavy-immediate",
      type: "text",
      author: "assistant",
      timestamp: "10:02",
      text: [
        "# Stable heading",
        ...Array.from({ length: 28 }, (_, index) => `Line ${index + 1}`),
      ].join("\n"),
    };

    const { container, rerender } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        preferImmediateHeavyRender
      />,
    );

    expect(
      await screen.findByRole("heading", { name: "Stable heading" }),
    ).toBeInTheDocument();

    rerender(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    expect(
      screen.getByRole("heading", { name: "Stable heading" }),
    ).toBeInTheDocument();
    expect(
      container.querySelector(".deferred-markdown-placeholder"),
    ).not.toBeInTheDocument();
  });

  it("shows relative paths and diff counts for diff cards", () => {
    const message: DiffMessage = {
      id: "message-4",
      type: "diff",
      author: "assistant",
      timestamp: "10:03",
      changeType: "edit",
      diff: [
        "@@ -1,3 +1,4 @@",
        "-before",
        "+after",
        " shared",
        "+extra",
        " shared-again",
        "-deleted",
      ].join("\n"),
      filePath: "/repo/src/app.ts",
      summary: "Updated app.ts",
    };

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        workspaceRoot="/repo"
      />,
    );

    expect(screen.getByText("src/app.ts")).toBeInTheDocument();
    expect(screen.queryByText("/repo/src/app.ts")).not.toBeInTheDocument();
    expect(screen.getByText("+2")).toBeInTheDocument();
    expect(screen.getByText("-2")).toBeInTheDocument();
  });

  it("keeps diff actions in the file header and lets the diff body span the remaining columns", () => {
    const message: DiffMessage = {
      id: "message-diff-layout",
      type: "diff",
      author: "assistant",
      timestamp: "10:03",
      changeType: "create",
      diff: Array.from(
        { length: 16 },
        (_, index) => `+const value${index + 1} = "${"x".repeat(120)}";`,
      ).join("\n"),
      filePath: "/repo/src/wide.ts",
      summary: "Added a wide fixture",
    };

    const { container } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onOpenDiffPreview={vi.fn()}
        onUserInputSubmit={vi.fn()}
        workspaceRoot="/repo"
      />,
    );

    const fileRow = container.querySelector(".diff-file-row");
    const diffRow = container.querySelector(".diff-row");
    const actions = fileRow?.querySelector(".diff-card-actions");

    expect(fileRow).not.toBeNull();
    expect(diffRow).not.toBeNull();
    expect(actions).not.toBeNull();
    expect(
      within(actions as HTMLElement).getByRole("button", {
        name: "Open diff preview",
      }),
    ).toBeInTheDocument();
    expect(
      within(actions as HTMLElement).getByRole("button", { name: "Copy diff" }),
    ).toBeInTheDocument();
    expect(
      within(actions as HTMLElement).getByRole("button", {
        name: "Expand diff",
      }),
    ).toBeInTheDocument();
    expect(diffRow?.querySelector(".command-row-actions")).toBeNull();
    expect(diffRow?.querySelector(".diff-row-body")).not.toBeNull();
    expect(diffRow?.children).toHaveLength(2);
  });

  it("renders agent changed files with open actions", () => {
    const onOpenSourceLink = vi.fn();
    const message: FileChangesMessage = {
      id: "message-files",
      type: "fileChanges",
      author: "assistant",
      timestamp: "10:04",
      title: "Agent changed 2 files",
      files: [
        { path: "/repo/src/app.ts", kind: "modified" },
        { path: "/repo/src/new.ts", kind: "created" },
      ],
    };

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onOpenSourceLink={onOpenSourceLink}
        onUserInputSubmit={vi.fn()}
        workspaceRoot="/repo"
      />,
    );

    expect(screen.getByText("Agent changed 2 files")).toBeInTheDocument();
    expect(screen.getByText("src/app.ts")).toBeInTheDocument();
    expect(screen.getByText("src/new.ts")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Open src/app.ts" }));

    expect(onOpenSourceLink).toHaveBeenCalledWith({
      path: "/repo/src/app.ts",
      openInNewTab: false,
    });
  });

  it("collapses long agent changed file lists until expanded", () => {
    const message: FileChangesMessage = {
      id: "message-files-long",
      type: "fileChanges",
      author: "assistant",
      timestamp: "10:04",
      title: "Agent changed 7 files",
      files: Array.from({ length: 7 }, (_, index) => ({
        path: `/repo/src/file-${index + 1}.ts`,
        kind: "modified" as const,
      })),
    };

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onOpenSourceLink={vi.fn()}
        onUserInputSubmit={vi.fn()}
        workspaceRoot="/repo"
      />,
    );

    expect(screen.getByText("Agent changed 7 files")).toBeInTheDocument();
    expect(screen.queryByText("src/file-1.ts")).not.toBeInTheDocument();

    fireEvent.click(
      screen.getByRole("button", { name: "Expand changed files" }),
    );

    expect(
      screen.getByRole("button", { name: "Open src/file-1.ts" }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Copy src/file-1.ts" }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Collapse changed files" }),
    ).toBeInTheDocument();

    fireEvent.click(
      screen.getByRole("button", { name: "Collapse changed files" }),
    );

    expect(screen.queryByText("src/file-1.ts")).not.toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Expand changed files" }),
    ).toBeInTheDocument();
  });

  it("renders six changed files expanded without a collapse control", () => {
    const message: FileChangesMessage = {
      id: "message-files-threshold",
      type: "fileChanges",
      author: "assistant",
      timestamp: "10:04",
      title: "Agent changed 6 files",
      files: Array.from({ length: 6 }, (_, index) => ({
        path: `/repo/src/file-${index + 1}.ts`,
        kind: "modified" as const,
      })),
    };

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onOpenSourceLink={vi.fn()}
        onUserInputSubmit={vi.fn()}
        workspaceRoot="/repo"
      />,
    );

    expect(
      screen.getByRole("button", { name: "Open src/file-1.ts" }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Expand changed files" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Collapse changed files" }),
    ).not.toBeInTheDocument();
  });

  it("auto-expands long changed file lists during search without mutating collapse state", () => {
    const message: FileChangesMessage = {
      id: "message-files-search",
      type: "fileChanges",
      author: "assistant",
      timestamp: "10:04",
      title: "Agent changed 7 files",
      files: Array.from({ length: 7 }, (_, index) => ({
        path: `/repo/src/file-${index + 1}.ts`,
        kind: "modified" as const,
      })),
    };
    const { rerender } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onOpenSourceLink={vi.fn()}
        onUserInputSubmit={vi.fn()}
        searchQuery="file"
        workspaceRoot="/repo"
      />,
    );

    expect(
      screen.getByRole("button", { name: "Open src/file-1.ts" }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: /changed files/i }),
    ).not.toBeInTheDocument();

    rerender(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onOpenSourceLink={vi.fn()}
        onUserInputSubmit={vi.fn()}
        searchQuery=""
        workspaceRoot="/repo"
      />,
    );

    expect(screen.queryByText("src/file-1.ts")).not.toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Expand changed files" }),
    ).toBeInTheDocument();
  });

  it("shows canceled approvals as a resolved decision", () => {
    const message: ApprovalMessage = {
      id: "message-4",
      type: "approval",
      author: "assistant",
      timestamp: "10:03",
      title: "Approve edit",
      command: "apply_patch",
      detail: "Claude withdrew the request.",
      decision: "canceled",
    };

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
      />,
    );

    expect(screen.getByText("Decision: canceled")).toBeInTheDocument();
  });

  it("submits structured user input answers", async () => {
    const onUserInputSubmit = vi.fn();
    const message: UserInputRequestMessage = {
      declinable: false,
      id: "message-user-input",
      type: "userInputRequest",
      author: "assistant",
      timestamp: "10:04",
      title: "Codex needs input",
      detail: "Codex requested additional input for 2 questions.",
      state: "pending",
      questions: [
        {
          header: "Environment",
          id: "environment",
          question: "Which environment should I use?",
          options: [
            { label: "Production", description: "Use production." },
            { label: "Staging", description: "Use staging." },
          ],
        },
        {
          header: "API token",
          id: "apiToken",
          question: "Paste the temporary token.",
          isSecret: true,
        },
      ],
    };

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={onUserInputSubmit}
      />,
    );

    fireEvent.click(screen.getByRole("radio", { name: /Production/ }));
    fireEvent.change(screen.getByDisplayValue(""), {
      target: { value: "secret-123" },
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Submit answers" }));
      await Promise.resolve();
    });

    expect(onUserInputSubmit).toHaveBeenCalledWith("message-user-input", {
      environment: ["Production"],
      apiToken: ["secret-123"],
    });

    expect(
      screen.queryByText('Answer "Environment" before submitting.'),
    ).not.toBeInTheDocument();
  });

  it("submits every Claude question including multi-select and Other", async () => {
    const onUserInputSubmit = vi.fn();
    const message: UserInputRequestMessage = {
      declinable: false,
      id: "message-claude-user-input",
      type: "userInputRequest",
      author: "assistant",
      timestamp: "10:04",
      title: "Claude needs your input",
      detail: "Answer Claude's 2 questions to continue.",
      state: "pending",
      questions: [
        {
          header: "Scope",
          id: "claude-question-1",
          isOther: true,
          question: "Which scope should I use?",
          options: [
            { label: "Focused", description: "Only this module." },
            { label: "Broad", description: "The whole workspace." },
          ],
        },
        {
          header: "Checks",
          id: "claude-question-2",
          isOther: true,
          multiSelect: true,
          question: "Which checks should I run?",
          options: [
            { label: "Tests", description: "Run tests." },
            { label: "Lint", description: "Run lint." },
          ],
        },
      ],
    };

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={onUserInputSubmit}
      />,
    );

    fireEvent.click(screen.getByRole("radio", { name: /Focused/ }));
    fireEvent.click(screen.getByRole("checkbox", { name: /Tests/ }));
    fireEvent.click(screen.getAllByRole("checkbox", { name: "Other" })[0]!);
    fireEvent.change(screen.getByRole("textbox"), {
      target: { value: "Smoke check" },
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Submit answers" }));
      await Promise.resolve();
    });

    expect(onUserInputSubmit).toHaveBeenCalledWith(
      "message-claude-user-input",
      {
        "claude-question-1": ["Focused"],
        "claude-question-2": ["Tests", "Smoke check"],
      },
    );
  });

  it("submits MCP elicitation form content", () => {
    const onMcpElicitationSubmit = vi.fn();
    const message: McpElicitationRequestMessage = {
      id: "message-mcp",
      type: "mcpElicitationRequest",
      author: "assistant",
      timestamp: "10:05",
      title: "Codex needs MCP input",
      detail:
        "MCP server deployment-helper requested additional structured input.",
      state: "pending",
      request: {
        threadId: "thread-1",
        turnId: "turn-1",
        serverName: "deployment-helper",
        mode: "form",
        message: "Confirm the deployment settings.",
        requestedSchema: {
          type: "object",
          properties: {
            environment: {
              type: "string",
              title: "Environment",
              oneOf: [
                { const: "production", title: "Production" },
                { const: "staging", title: "Staging" },
              ],
            },
            replicas: {
              type: "integer",
              title: "Replicas",
            },
            notify: {
              type: "boolean",
              title: "Notify team",
            },
          },
          required: ["environment", "replicas", "notify"],
        },
      },
    };

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        onMcpElicitationSubmit={onMcpElicitationSubmit}
      />,
    );

    fireEvent.click(screen.getByRole("radio", { name: "Production" }));
    fireEvent.change(screen.getByRole("spinbutton"), {
      target: { value: "3" },
    });
    fireEvent.click(screen.getByRole("radio", { name: "Yes" }));
    fireEvent.click(screen.getByRole("button", { name: "Accept" }));

    expect(onMcpElicitationSubmit).toHaveBeenCalledWith(
      "message-mcp",
      "accept",
      {
        environment: "production",
        replicas: 3,
        notify: true,
      },
    );
  });

  it("blocks MCP elicitation submission when a number is out of range", () => {
    const onMcpElicitationSubmit = vi.fn();
    const message: McpElicitationRequestMessage = {
      id: "message-mcp-range",
      type: "mcpElicitationRequest",
      author: "assistant",
      timestamp: "10:05",
      title: "Codex needs MCP input",
      detail:
        "MCP server deployment-helper requested additional structured input.",
      state: "pending",
      request: {
        threadId: "thread-1",
        turnId: "turn-1",
        serverName: "deployment-helper",
        mode: "form",
        message: "Confirm the deployment settings.",
        requestedSchema: {
          type: "object",
          properties: {
            replicas: {
              type: "integer",
              title: "Replicas",
              minimum: 2,
              maximum: 5,
            },
          },
          required: ["replicas"],
        },
      },
    };

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        onMcpElicitationSubmit={onMcpElicitationSubmit}
      />,
    );

    fireEvent.change(screen.getByRole("spinbutton"), {
      target: { value: "1" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Accept" }));

    expect(onMcpElicitationSubmit).not.toHaveBeenCalled();
    expect(
      screen.getByText('"Replicas" must be at least 2.'),
    ).toBeInTheDocument();
  });

  it("blocks MCP elicitation submission when string and array constraints are violated", () => {
    const onMcpElicitationSubmit = vi.fn();
    const message: McpElicitationRequestMessage = {
      id: "message-mcp-constraints",
      type: "mcpElicitationRequest",
      author: "assistant",
      timestamp: "10:05",
      title: "Codex needs MCP input",
      detail:
        "MCP server deployment-helper requested additional structured input.",
      state: "pending",
      request: {
        threadId: "thread-1",
        turnId: "turn-1",
        serverName: "deployment-helper",
        mode: "form",
        message: "Confirm the deployment settings.",
        requestedSchema: {
          type: "object",
          properties: {
            ticket: {
              type: "string",
              title: "Ticket",
              minLength: 3,
            },
            reviewers: {
              type: "array",
              title: "Reviewers",
              items: {
                type: "string",
                anyOf: [
                  { const: "alice", title: "Alice" },
                  { const: "bob", title: "Bob" },
                ],
              },
              maxItems: 1,
            },
          },
          required: ["ticket", "reviewers"],
        },
      },
    };

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        onMcpElicitationSubmit={onMcpElicitationSubmit}
      />,
    );

    fireEvent.change(screen.getByRole("textbox"), { target: { value: "ab" } });
    fireEvent.click(screen.getByRole("checkbox", { name: "Alice" }));
    fireEvent.click(screen.getByRole("checkbox", { name: "Bob" }));
    fireEvent.click(screen.getByRole("button", { name: "Accept" }));

    expect(onMcpElicitationSubmit).not.toHaveBeenCalled();
    expect(
      screen.getByText('"Ticket" must be at least 3 characters.'),
    ).toBeInTheDocument();

    fireEvent.change(screen.getByRole("textbox"), {
      target: { value: "abc-123" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Accept" }));

    expect(onMcpElicitationSubmit).not.toHaveBeenCalled();
    expect(
      screen.getByText('"Reviewers" must include at most 1 selections.'),
    ).toBeInTheDocument();
  });

  it("submits generic Codex app request JSON results", () => {
    const onCodexAppRequestSubmit = vi.fn();
    const message: CodexAppRequestMessage = {
      id: "message-codex-request",
      type: "codexAppRequest",
      author: "assistant",
      timestamp: "10:06",
      title: "Codex needs a tool result",
      detail: "Codex requested a result for `search_workspace`.",
      method: "item/tool/call",
      params: {
        toolName: "search_workspace",
        arguments: {
          pattern: "Codex",
        },
      },
      state: "pending",
    };

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        onCodexAppRequestSubmit={onCodexAppRequestSubmit}
      />,
    );

    fireEvent.change(screen.getByRole("textbox"), {
      target: { value: '{\n  "matches": ["docs/bugs.md"]\n}' },
    });
    fireEvent.click(screen.getByRole("button", { name: "Submit JSON result" }));

    expect(onCodexAppRequestSubmit).toHaveBeenCalledWith(
      "message-codex-request",
      {
        matches: ["docs/bugs.md"],
      },
    );
  });

  it("opens assistant file links through the source callback", () => {
    const message: TextMessage = {
      id: "message-5",
      type: "text",
      author: "assistant",
      timestamp: "10:04",
      text: "[experience.tex#L63](experience.tex#L63)",
    };
    const onOpenSourceLink = vi.fn();

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        onOpenSourceLink={onOpenSourceLink}
        workspaceRoot="/repo"
      />,
    );

    fireEvent.click(screen.getByRole("link", { name: "experience.tex#L63" }));

    expect(onOpenSourceLink).toHaveBeenCalledWith({
      path: "/repo/experience.tex",
      line: 63,
      openInNewTab: false,
    });
  });

  it("opens assistant absolute Windows file links through the source callback", () => {
    const message: TextMessage = {
      id: "message-5b",
      type: "text",
      author: "assistant",
      timestamp: "10:04",
      text: "[route_post_processing_service.dart:469](C:/github/Personal/fit_friends/lib/services/route_post_processing_service.dart#L469)",
    };
    const onOpenSourceLink = vi.fn();

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        onOpenSourceLink={onOpenSourceLink}
        workspaceRoot="C:/github/Personal/TermAl"
      />,
    );

    fireEvent.click(
      screen.getByRole("link", {
        name: "route_post_processing_service.dart:469",
      }),
    );

    expect(onOpenSourceLink).toHaveBeenCalledWith({
      path: "C:/github/Personal/fit_friends/lib/services/route_post_processing_service.dart",
      line: 469,
      openInNewTab: false,
    });
  });

  it("opens assistant absolute Linux file links through the source callback", () => {
    const message: TextMessage = {
      id: "message-5c",
      type: "text",
      author: "assistant",
      timestamp: "10:04",
      text: "[route_post_processing_service.dart:469](/home/grzeg/projects/fit_friends/lib/services/route_post_processing_service.dart#L469)",
    };
    const onOpenSourceLink = vi.fn();

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        onOpenSourceLink={onOpenSourceLink}
        workspaceRoot="/repo"
      />,
    );

    fireEvent.click(
      screen.getByRole("link", {
        name: "route_post_processing_service.dart:469",
      }),
    );

    expect(onOpenSourceLink).toHaveBeenCalledWith({
      path: "/home/grzeg/projects/fit_friends/lib/services/route_post_processing_service.dart",
      line: 469,
      openInNewTab: false,
    });
  });

  it("autolinks bare assistant file references through the source callback", () => {
    const message: TextMessage = {
      id: "message-6",
      type: "text",
      author: "assistant",
      timestamp: "10:05",
      text: "The Microsoft scope bullet needs more evidence in experience.tex#L63.",
    };
    const onOpenSourceLink = vi.fn();

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        onOpenSourceLink={onOpenSourceLink}
        workspaceRoot="/repo"
      />,
    );

    fireEvent.click(screen.getByRole("link", { name: "experience.tex#L63" }));

    expect(onOpenSourceLink).toHaveBeenCalledWith({
      path: "/repo/experience.tex",
      line: 63,
      openInNewTab: false,
    });
  });

  it("opens inline assistant file references through the source callback", () => {
    const message: TextMessage = {
      id: "message-7",
      type: "text",
      author: "assistant",
      timestamp: "10:06",
      text: "Text like `experience.tex.#L63` should stay clickable.",
    };
    const onOpenSourceLink = vi.fn();

    render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        onOpenSourceLink={onOpenSourceLink}
        workspaceRoot="/repo"
      />,
    );

    fireEvent.click(screen.getByRole("link", { name: "experience.tex.#L63" }));

    expect(onOpenSourceLink).toHaveBeenCalledWith({
      path: "/repo/experience.tex",
      line: 63,
      openInNewTab: false,
    });
  });

  it("renders a live connection-retry notice with spinner and present-tense heading", () => {
    const message: TextMessage = {
      id: "message-retry-live",
      type: "text",
      author: "assistant",
      timestamp: "15:47:58",
      text: "Connection dropped before the response finished. Retrying automatically (attempt 2 of 5).",
    };

    const { container } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        isLatestAssistantMessage
      />,
    );

    expect(
      screen.getByRole("heading", {
        name: "Reconnecting to continue this turn",
      }),
    ).toBeInTheDocument();
    expect(screen.getByText("Attempt 2 of 5")).toBeInTheDocument();
    expect(
      container.querySelector(".connection-notice-spinner"),
    ).not.toBeNull();
    const card = container.querySelector(".connection-notice-card");
    expect(card?.classList.contains("connection-notice-card-resolved")).toBe(
      false,
    );
    expect(card?.getAttribute("aria-live")).toBe("polite");
  });

  it("renders a resolved connection-retry notice without spinner when later assistant output exists", () => {
    const message: TextMessage = {
      id: "message-retry-resolved",
      type: "text",
      author: "assistant",
      timestamp: "15:47:58",
      text: "Connection dropped before the response finished. Retrying automatically (attempt 2 of 5).",
    };

    const { container } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        isLatestAssistantMessage={false}
      />,
    );

    expect(
      screen.getByRole("heading", { name: "Connection recovered" }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("heading", {
        name: "Reconnecting to continue this turn",
      }),
    ).not.toBeInTheDocument();
    expect(container.querySelector(".connection-notice-spinner")).toBeNull();
    expect(
      container.querySelector(".connection-notice-card-resolved"),
    ).not.toBeNull();
    expect(
      container
        .querySelector(".connection-notice-card")
        ?.getAttribute("aria-live"),
    ).toBe("off");
    // Past-tense detail copy references the attempt the retry recovered from.
    expect(
      screen.getByText(/the turn continued after attempt 2 of 5\.$/),
    ).toBeInTheDocument();
  });

  it("renders an explicit resolved connection-retry display state", () => {
    const message: TextMessage = {
      id: "message-retry-resolved-explicit",
      type: "text",
      author: "assistant",
      timestamp: "15:47:58",
      text: "Connection dropped before the response finished. Retrying automatically (attempt 2 of 5).",
    };

    const { container } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        connectionRetryDisplayState="resolved"
      />,
    );

    expect(
      screen.getByRole("heading", { name: "Connection recovered" }),
    ).toBeInTheDocument();
    expect(
      screen.getByText(
        "Connection dropped briefly; the turn continued after attempt 2 of 5.",
      ),
    ).toBeInTheDocument();
    expect(container.querySelector(".connection-notice-spinner")).toBeNull();
    const card = container.querySelector(".connection-notice-card");
    expect(card?.getAttribute("aria-live")).toBe("off");
    expect(
      container.querySelector(".connection-notice-card-resolved"),
    ).not.toBeNull();
  });

  it("renders a superseded connection-retry notice without claiming recovery", () => {
    const message: TextMessage = {
      id: "message-retry-superseded",
      type: "text",
      author: "assistant",
      timestamp: "15:47:58",
      text: "Connection dropped before the response finished. Retrying automatically (attempt 2 of 5).",
    };

    const { container } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        connectionRetryDisplayState="superseded"
      />,
    );

    expect(
      screen.getByRole("heading", { name: "Retry superseded" }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("heading", { name: "Connection recovered" }),
    ).not.toBeInTheDocument();
    expect(container.querySelector(".connection-notice-spinner")).toBeNull();
    expect(
      screen.getByText("A newer reconnect attempt continued the turn."),
    ).toBeInTheDocument();
    const card = container.querySelector(".connection-notice-card");
    expect(card?.getAttribute("aria-live")).toBe("off");
    expect(
      container.querySelector(".connection-notice-card-settled"),
    ).not.toBeNull();
  });

  it("renders an inactive latest connection-retry notice without a live spinner", () => {
    const message: TextMessage = {
      id: "message-retry-inactive",
      type: "text",
      author: "assistant",
      timestamp: "15:47:58",
      text: "Connection dropped before the response finished. Retrying automatically.",
    };

    const { container } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        connectionRetryDisplayState="inactive"
      />,
    );

    expect(
      screen.getByRole("heading", { name: "Connection retry ended" }),
    ).toBeInTheDocument();
    expect(
      screen.getByText("The session is no longer running this turn."),
    ).toBeInTheDocument();
    expect(container.querySelector(".connection-notice-spinner")).toBeNull();
    expect(
      container
        .querySelector(".connection-notice-card")
        ?.getAttribute("aria-live"),
    ).toBe("off");
    expect(
      container.querySelector(".connection-notice-card-settled"),
    ).not.toBeNull();
  });

  it("renders an inactive connection-retry notice with the attempt chip", () => {
    const message: TextMessage = {
      id: "message-retry-inactive-attempt",
      type: "text",
      author: "assistant",
      timestamp: "15:47:58",
      text: "Connection dropped before the response finished. Retrying automatically (attempt 2 of 5).",
    };

    const { container } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        connectionRetryDisplayState="inactive"
      />,
    );

    expect(
      screen.getByRole("heading", { name: "Connection retry ended" }),
    ).toBeInTheDocument();
    expect(screen.getByText("Attempt 2 of 5")).toBeInTheDocument();
    expect(
      screen.getByText("The session is no longer running this turn."),
    ).toBeInTheDocument();
    expect(container.querySelector(".connection-notice-spinner")).toBeNull();
    expect(
      container.querySelector(".connection-notice-card-settled"),
    ).not.toBeNull();
  });

  it("hides the attempt chip and uses the generic copy when the retry notice omits the attempt suffix", () => {
    // Legacy / fallback backend path: `summarize_retryable_connectivity_error`
    // emits `"Connection dropped before the response finished. Retrying automatically."`
    // (no parenthesized attempt counter), so `parseConnectionRetryNotice`
    // returns `attemptLabel: null`. Both the chip and the past-tense
    // attempt-specific detail must be absent on the resolved render, and
    // likewise the attempt chip on the live render.
    const message: TextMessage = {
      id: "message-retry-no-attempt",
      type: "text",
      author: "assistant",
      timestamp: "15:47:58",
      text: "Connection dropped before the response finished. Retrying automatically.",
    };

    const { rerender, container } = render(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        isLatestAssistantMessage
      />,
    );

    // Live render: spinner + present-tense heading, but no attempt chip.
    expect(
      screen.getByRole("heading", {
        name: "Reconnecting to continue this turn",
      }),
    ).toBeInTheDocument();
    expect(
      container.querySelector(".connection-notice-spinner"),
    ).not.toBeNull();
    expect(screen.queryByText(/^Attempt \d+ of \d+$/)).toBeNull();

    rerender(
      <MessageCard
        message={message}
        onApprovalDecision={vi.fn()}
        onUserInputSubmit={vi.fn()}
        isLatestAssistantMessage={false}
      />,
    );

    // Resolved render: generic past-tense detail, no attempt chip.
    expect(
      screen.getByRole("heading", { name: "Connection recovered" }),
    ).toBeInTheDocument();
    expect(container.querySelector(".connection-notice-spinner")).toBeNull();
    expect(screen.queryByText(/^Attempt \d+ of \d+$/)).toBeNull();
    expect(
      screen.getByText(
        "Connection dropped briefly; the turn continued after an automatic retry.",
      ),
    ).toBeInTheDocument();
  });
});
