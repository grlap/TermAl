import { act, fireEvent, render, waitFor, within } from "@testing-library/react";
import type { ComponentProps, ReactNode } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { SessionPaneView } from "./SessionPaneView";
import { SessionWaitsContext } from "./session-waits-context";
import type { SessionWaitView } from "./session-waits";
import {
  resetSessionStoreForTesting,
  upsertSessionStoreSession,
} from "./session-store";
import type { Session } from "./types";
import type { WorkspacePane } from "./workspace-types";
import type { RenderMessageCard } from "./panels/virtualized-conversation-types";

vi.mock("./api", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./api")>()),
  listMailboxes: vi.fn().mockResolvedValue([]),
}));

const scrollMockState = vi.hoisted(() => ({
  params: [] as Array<{
    activeSession: Session | null;
    deferContentScrollEffects: boolean;
    visibleContentSignature: string;
    visibleLastMessageAuthor: string | undefined;
  }>,
}));

vi.mock("./SessionPaneView.scroll", async () => {
  const React = await import("react");

  return {
    useSessionPaneScrollState: (params: {
      activeSession: Session | null;
      deferContentScrollEffects: boolean;
      visibleContentSignature: string;
      visibleLastMessageAuthor: string | undefined;
    }) => {
      scrollMockState.params.push(params);
      return {
        handleConversationSearchItemMount: vi.fn(),
        handleMessageStackScroll: vi.fn(),
        handleMessageStackTouchStart: vi.fn(),
        handleMessageStackUserScrollIntent: vi.fn(),
        liveTailPinned: true,
        messageStackRef: React.createRef<HTMLElement>(),
        newResponseIndicatorLabel: "New response",
        scrollMessageStackByPage: vi.fn(),
        scrollMessageStackToBoundary: vi.fn(),
        scrollSessionMessageStackByPageJump: vi.fn(),
        showNewResponseIndicator: false,
      };
    },
  };
});

vi.mock("./panels/AgentSessionPanel", async () => {
  const { useSessionRecordSnapshot } = await import("./session-store");

  return {
    AgentSessionPanel: (props: { activeSessionId: string | null; renderMessageCard: RenderMessageCard }) => {
      const activeSession = useSessionRecordSnapshot(props.activeSessionId);
      return (
        <div data-testid="agent-session-panel">
          <div>{props.activeSessionId}</div>
          {activeSession?.messages.map((message) =>
            message.type === "text" ? (
              <div key={message.id}>{message.source?.kind === "mailbox"
                ? props.renderMessageCard(message, false, () => {}, async () => {}, () => {}, () => {})
                : message.text}</div>
            ) : null,
          )}
        </div>
      );
    },
    AgentSessionPanelFooter: ({ queueStatus }: { queueStatus?: ReactNode }) => <footer data-testid="agent-session-footer">{queueStatus}</footer>,
  };
});

vi.mock("./panels/PaneTabs", () => ({
  PaneTabs: () => <div data-testid="pane-tabs" />,
}));

function latestScrollParams() {
  return scrollMockState.params[scrollMockState.params.length - 1];
}

function makeSession(overrides: Partial<Session> = {}): Session {
  return {
    id: "session-1",
    name: "Session One",
    emoji: "AI",
    agent: "Codex",
    workdir: "/repo",
    projectId: null,
    model: "gpt-5",
    status: "active",
    preview: "Working",
    messagesLoaded: true,
    pendingPrompts: [],
    messages: [
      {
        id: "message-user-1",
        type: "text",
        timestamp: "10:00",
        author: "you",
        text: "Build it.",
      },
    ],
    ...overrides,
  };
}

function makePane(sessionId: string): WorkspacePane {
  return {
    id: "pane-1",
    tabs: [{ id: "tab-session-1", kind: "session", sessionId }],
    activeTabId: "tab-session-1",
    activeSessionId: sessionId,
    viewMode: "session",
    lastSessionViewMode: "session",
    sourcePath: null,
  };
}

function makeSessionPaneViewProps(
  session: Session,
  overrides: Partial<ComponentProps<typeof SessionPaneView>> = {},
): ComponentProps<typeof SessionPaneView> {
  const props: ComponentProps<typeof SessionPaneView> = {
    pane: makePane(session.id),
    codexState: {},
    projectLookup: new Map(),
    remoteLookup: new Map(),
    delegationWaits: [],
    sessionLookup: new Map([[session.id, session]]),
    isActive: true,
    isLoading: false,
    isSending: false,
    isStopping: false,
    isKilling: false,
    isUpdating: false,
    isRefreshingModelOptions: false,
    modelOptionsError: null,
    agentCommands: [],
    hasLoadedAgentCommands: true,
    isRefreshingAgentCommands: false,
    agentCommandsError: null,
    sessionSettingNotice: null,
    paneShouldStickToBottomRef: { current: {} },
    paneScrollPositionsRef: { current: {} },
    paneContentSignaturesRef: { current: {} },
    paneMessageContentSignaturesRef: { current: {} },
    pendingScrollToBottomRequest: null,
    windowId: "window-1",
    draggedTab: null,
    getKnownDraggedTab: () => null,
    editorAppearance: "light",
    editorFontSizePx: 13,
    onActivatePane: vi.fn(),
    onSelectTab: vi.fn(),
    onCloseTab: vi.fn(),
    onSplitPane: vi.fn(),
    onTabDragStart: vi.fn(),
    onTabDragEnd: vi.fn(),
    onTabDrop: vi.fn(),
    onPaneViewModeChange: vi.fn(),
    onOpenSourceTab: vi.fn(),
    onOpenDiffPreviewTab: vi.fn(),
    onOpenGitStatusDiffPreviewTab: vi.fn(),
    onOpenFilesystemTab: vi.fn(),
    onOpenGitStatusTab: vi.fn(),
    onOpenTerminalTab: vi.fn(),
    onOpenInstructionDebuggerTab: vi.fn(),
    onOpenCanvasTab: vi.fn(),
    onUpsertCanvasSessionCard: vi.fn(),
    onRemoveCanvasSessionCard: vi.fn(),
    onSetCanvasZoom: vi.fn(),
    onPaneSourcePathChange: vi.fn(),
    onOpenConversationFromDiff: vi.fn(),
    onInsertReviewIntoPrompt: vi.fn(),
    onDraftCommit: vi.fn(),
    onDraftAttachmentsAdd: vi.fn(),
    onDraftAttachmentRemove: vi.fn(),
    onComposerError: vi.fn(),
    onSend: vi.fn(() => true),
    onCancelQueuedPrompt: vi.fn(),
    onApprovalDecision: vi.fn(),
    onUserInputSubmit: vi.fn(),
    onMcpElicitationSubmit: vi.fn(),
    onCodexAppRequestSubmit: vi.fn(),
    onStopSession: vi.fn(),
    onKillSession: vi.fn(),
    onRenameSessionRequest: vi.fn(),
    onScrollToBottomRequestHandled: vi.fn(),
    onSessionSettingsChange: vi.fn(),
    onArchiveCodexThread: vi.fn(),
    onCompactCodexThread: vi.fn(),
    onForkCodexThread: vi.fn(),
    onRefreshSessionModelOptions: vi.fn(),
    onRefreshAgentCommands: vi.fn(),
    onCreateConversationMarker: vi.fn(),
    onDeleteConversationMarker: vi.fn(),
    onRollbackCodexThread: vi.fn(),
    onUnarchiveCodexThread: vi.fn(),
    onOrchestratorStateUpdated: vi.fn(),
    renderControlPanel: () => <div />,
    renderControlPanelPaneBarStatus: () => null,
    renderControlPanelPaneBarActions: () => <div />,
    workspaceFilesChangedEvent: null,
    backendConnectionState: "connected",
  };

  return { ...props, ...overrides };
}

function renderSessionPaneView(
  session: Session,
  overrides: Partial<ComponentProps<typeof SessionPaneView>> = {},
) {
  return render(
    <SessionPaneView {...makeSessionPaneViewProps(session, overrides)} />,
  );
}

describe("SessionPaneView session-store synchronization", () => {
  it("opens a known mailbox header source through the pane's existing session navigation", () => {
    const target = makeSession({ id: "peer-session", name: "Engram::Merger", messages: [] });
    const viewer = makeSession({ messages: [{
      id: "header-navigation", type: "text", author: "you", timestamp: "10:05", text: "wake",
      source: { kind: "mailbox", sessionId: target.id, name: target.name,
        mailbox: { mailboxId: "navigation-mailbox", messageId: "wake-1", sequence: 1, unreadCount: 1 } },
    }] });
    upsertSessionStoreSession({ session: viewer, committedDraft: "", draftAttachments: [] });
    const onOpenConversationFromDiff = vi.fn();
    const rendered = renderSessionPaneView(viewer, {
      sessionLookup: new Map([[viewer.id, viewer], [target.id, target]]),
      onOpenConversationFromDiff,
    });
    fireEvent.click(within(rendered.container).getByRole("button", { name: "Open session Engram::Merger" }));
    expect(onOpenConversationFromDiff).toHaveBeenCalledExactlyOnceWith(target.id, "pane-1");
    rendered.rerender(<SessionPaneView {...makeSessionPaneViewProps(viewer, {
      onOpenConversationFromDiff,
    })} />);
    expect(within(rendered.container).queryByRole("button", { name: "Open session Engram::Merger" })).toBeNull();
    expect(rendered.container.querySelector(".message-meta-author")).toHaveTextContent(target.name);
  });

  it("keeps queue feedback outside the transcript when a stopped session receives a new prompt", () => {
    vi.useFakeTimers();
    const session = makeSession({ status: "idle", queuePaused: true, preview: "Turn stopped by user." });
    const publish = (next: Session) => act(() =>
      upsertSessionStoreSession({ session: next, committedDraft: "", draftAttachments: [] }));
    publish(session);
    const view = renderSessionPaneView(session);
    const transcript = within(view.container).getByLabelText("Session transcript");
    const prompt = { id: "local-prompt", timestamp: "10:01", text: "Next command" };
    publish({ ...session, pendingPrompts: [{ ...prompt, localOnly: true }] });
    expect(view.queryByRole("button", { name: "Resume queued prompts" })).toBeNull();
    publish({ ...session, pendingPrompts: [prompt] });
    expect(transcript).not.toContainElement(view.getByRole("button", { name: "Resume queued prompts" }));
    publish({ ...session, pendingPrompts: [prompt],
      promptDeliveries: [{ promptId: prompt.id, attempt: 1, disposition: "ambiguous" }] });
    act(() => vi.advanceTimersByTime(5000));
    expect(transcript).not.toContainElement(view.getByText("Delivery outcome unknown"));
    expect(view.getByRole("button", { name: "Dismiss" })).toBeEnabled();
  });

  it("passes local sending, stopping and delegation waits to the trailing slot", () => {
    vi.useFakeTimers();
    const session = makeSession({ status: "idle" });
    const props = makeSessionPaneViewProps(session);
    const view = render(
      <SessionWaitsContext.Provider value={{}}>
        <SessionPaneView {...props} isSending />
      </SessionWaitsContext.Provider>,
    );
    const slot = view.container.querySelector(".transcript-activity-slot")!;
    expect(slot).toBeEmptyDOMElement();
    act(() => vi.advanceTimersByTime(5000));
    expect(slot).toHaveTextContent("Agent is working");
    view.rerender(
      <SessionWaitsContext.Provider value={{}}>
        <SessionPaneView {...props} isStopping />
      </SessionWaitsContext.Provider>,
    );
    act(() => vi.advanceTimersByTime(5000));
    expect(slot).toHaveTextContent("Agent is stopping");
    const waitView: SessionWaitView = {
      waitId: "wait-1",
      kind: "delegations",
      sessionId: session.id,
      mode: "all",
      createdAt: "2026-09-11T23:00:00Z",
      title: "Review",
      registration: "pending",
      members: [
        { id: "child-1", origin: { kind: "local" }, condition: "outstanding", reason: "running" },
      ],
      satisfiedCount: 0,
      attentionCount: 0,
      totalCount: 1,
      delivery: "awaitingCondition",
    };
    view.rerender(
      <SessionWaitsContext.Provider value={{ [session.id]: [waitView] }}>
        <SessionPaneView {...props} />
      </SessionWaitsContext.Provider>,
    );
    expect(slot).toHaveTextContent(/^Waiting$/);
    expect(view.getByRole("status")).toHaveTextContent("is waiting for delegated sessions");
    view.rerender(
      <SessionWaitsContext.Provider value={{}}>
        <SessionPaneView {...props} />
      </SessionWaitsContext.Provider>,
    );
    expect(view.container.querySelector(".transcript-activity-slot")).toBe(slot);
    act(() => vi.advanceTimersByTime(4000));
    expect(slot).toBeEmptyDOMElement();
  });

  it("keeps one trailing activity slot across working, stopping and queued store updates", () => {
    vi.useFakeTimers();
    const session = makeSession();
    const active = { ...session, messages: [...session.messages, {
      id: "finished-command", author: "assistant", type: "command", timestamp: "10:01",
      command: "pwd", output: "/repo", status: "success",
    }] } as Session;
    const view = renderSessionPaneView(active);
    expect(view.container.querySelectorAll(".transcript-activity-slot").length,
      "reserved trailing slot count after successful command").toBe(1);
    const slot = view.container.querySelector(".transcript-activity-slot")!;
    expect(slot).toHaveTextContent("Agent is working");
    expect(slot).toHaveAttribute("data-waiting", "true");
    expect(slot.parentElement?.lastElementChild).toBe(slot);
    expect(slot.closest(".streaming-markdown-height-content")).toBeNull();
    expect(slot).toHaveAttribute("aria-hidden", "true");
    const publish = (patch: Partial<Session>) => act(() => upsertSessionStoreSession({
      session: { ...active, ...patch }, committedDraft: "", draftAttachments: [],
    }));
    publish({ status: "stopping" });
    act(() => vi.advanceTimersByTime(5000));
    expect(slot).toHaveTextContent("Agent is stopping");
    const pendingPrompts = [{ id: "queued-next", timestamp: "10:02", text: "Next task" }];
    publish({ status: "idle", pendingPrompts });
    act(() => vi.advanceTimersByTime(5000));
    expect(slot).toHaveTextContent("Agent is working");
    publish({ status: "idle", pendingPrompts, queuePaused: true });
    act(() => vi.advanceTimersByTime(4000));
    expect(slot).toBeEmptyDOMElement();
    const finishedMessages: Session["messages"] = [...active.messages, {
      id: "streaming-answer", author: "assistant", type: "text", timestamp: "10:03", text: "Streaming...",
    }];
    publish({ status: "active", messages: finishedMessages });
    expect(slot).toHaveTextContent("Agent is working");
    publish({ status: "idle", messages: finishedMessages });
    act(() => vi.advanceTimersByTime(4000));
    expect(view.container.querySelector(".transcript-activity-slot")).toBe(slot);
    expect(slot).toHaveAttribute("data-waiting", "false");
    view.unmount();
  });

  afterEach(() => {
    resetSessionStoreForTesting();
    scrollMockState.params = [];
    vi.clearAllMocks();
    vi.useRealTimers();
  });

  it("uses the store-backed session for scroll signatures before broad session props update", async () => {
    const staleSession = makeSession();
    const freshSession = makeSession({
      preview: "Assistant replied.",
      messages: [
        ...staleSession.messages,
        {
          id: "message-assistant-1",
          type: "text",
          timestamp: "10:01",
          author: "assistant",
          text: "Done.",
        },
      ],
    });
    upsertSessionStoreSession({
      session: staleSession,
      committedDraft: "",
      draftAttachments: [],
    });

    let rendered: ReturnType<typeof renderSessionPaneView> | null = null;
    await act(async () => {
      rendered = renderSessionPaneView(staleSession);
    });
    expect(latestScrollParams()?.activeSession?.messages).toHaveLength(1);
    expect(latestScrollParams()?.deferContentScrollEffects).toBe(false);

    await act(async () => {
      upsertSessionStoreSession({
        session: freshSession,
        committedDraft: "",
        draftAttachments: [],
      });
      await Promise.resolve();
    });

    await waitFor(() => {
      const latestParams = latestScrollParams();
      expect(latestParams?.activeSession).toBe(freshSession);
      expect(latestParams?.deferContentScrollEffects).toBe(true);
      expect(latestParams?.activeSession?.messages).toHaveLength(2);
      expect(latestParams?.visibleLastMessageAuthor).toBe("assistant");
      expect(latestParams?.visibleContentSignature).toContain(
        "message-assistant-1",
      );
      expect(rendered!.getByText("Done.")).toBeInTheDocument();
    });

    await act(async () => {
      rendered!.rerender(
        <SessionPaneView {...makeSessionPaneViewProps(freshSession)} />,
      );
      await Promise.resolve();
    });
    await waitFor(() => {
      const latestParams = latestScrollParams();
      expect(latestParams?.activeSession).toBe(freshSession);
      expect(latestParams?.deferContentScrollEffects).toBe(false);
    });

    act(() => {
      rendered?.unmount();
    });
  });

  it("uses the fallback session tab when the pane active session is missing from props", async () => {
    const missingSession = makeSession({
      id: "session-missing",
      messages: [
        {
          id: "message-missing",
          type: "text",
          timestamp: "10:00",
          author: "assistant",
          text: "Missing session should not become active.",
        },
      ],
    });
    const fallbackSession = makeSession({
      id: "session-fallback",
      messages: [
        {
          id: "message-fallback",
          type: "text",
          timestamp: "10:01",
          author: "assistant",
          text: "Fallback session is active.",
        },
      ],
    });
    const pane: WorkspacePane = {
      id: "pane-1",
      tabs: [
        { id: "tab-missing", kind: "session", sessionId: missingSession.id },
        { id: "tab-fallback", kind: "session", sessionId: fallbackSession.id },
      ],
      activeTabId: "tab-missing",
      activeSessionId: missingSession.id,
      viewMode: "session",
      lastSessionViewMode: "session",
      sourcePath: null,
    };
    upsertSessionStoreSession({
      session: missingSession,
      committedDraft: "",
      draftAttachments: [],
    });
    upsertSessionStoreSession({
      session: fallbackSession,
      committedDraft: "",
      draftAttachments: [],
    });

    let rendered: ReturnType<typeof renderSessionPaneView> | null = null;
    await act(async () => {
      rendered = renderSessionPaneView(fallbackSession, {
        pane,
        sessionLookup: new Map([[fallbackSession.id, fallbackSession]]),
      });
    });

    await waitFor(() => {
      const latestParams = latestScrollParams();
      expect(latestParams?.activeSession).toBe(fallbackSession);
      expect(latestParams?.deferContentScrollEffects).toBe(false);
      expect(rendered!.getByText("Fallback session is active.")).toBeInTheDocument();
    });

    act(() => {
      rendered?.unmount();
    });
  });
});
