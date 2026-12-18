import type { ComponentProps } from "react";
import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { CreateDelegationRequest } from "./api";
import {
  clickAndSettle,
  createScheduledAnimationFrameMocks,
  settleAsyncUi,
  withVerifiedNoReactActWarnings,
} from "./app-test-harness";
import { SessionPaneView } from "./SessionPaneView";
import { TestRunsProvider } from "./test-runs-context";
import { SessionWaitsContext } from "./session-waits-context";
import type { SessionWaitView } from "./session-waits";
import type { TestRunWaitRecord } from "./test-run-waits";
import { makeTestRun } from "./test-runs-fixtures";
import type { TestRunSummary } from "./test-runs";
import {
  resetSessionStoreForTesting,
  syncComposerSessionsStore,
} from "./session-store";
import { addSessionHistoryPageDemandListener } from "./session-history-demand";
import type {
  AgentCommand,
  DelegationSummary,
  DelegationWaitRecord,
  Project,
  RemoteConfig,
  Session,
} from "./types";
import type { WorkspacePane } from "./workspace-types";
import type {
  SpawnDelegationCommandResult,
} from "./delegation-commands";

const spawnDelegationCommandMock = vi.hoisted(() => vi.fn());
const resolveAgentCommandMock = vi.hoisted(() => vi.fn());
const fetchFileMock = vi.hoisted(() => vi.fn());

vi.mock("./api", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./api")>();

  return {
    ...actual,
    fetchFile: fetchFileMock,
    resolveAgentCommand: resolveAgentCommandMock,
  };
});

vi.mock("./delegation-commands", async (importOriginal) => {
  const actual =
    await importOriginal<typeof import("./delegation-commands")>();

  return {
    ...actual,
    spawnDelegationCommand: spawnDelegationCommandMock,
  };
});

vi.mock("./panels/AgentSessionPanel", async (importOriginal) => {
  const actual =
    await importOriginal<typeof import("./panels/AgentSessionPanel")>();

  return {
    ...actual,
    AgentSessionPanel: () => <div data-testid="agent-session-panel" />,
  };
});

vi.mock("./panels/PaneTabs", () => ({
  PaneTabs: () => <div data-testid="pane-tabs" />,
}));

vi.mock("./panels/SourcePanel", () => ({
  SourcePanel: ({
    fileState,
  }: {
    fileState: {
      content: string;
      path: string;
      status: string;
    };
  }) => (
    <div
      data-testid="source-panel"
      data-file-path={fileState.path}
      data-file-status={fileState.status}
    >
      {fileState.content}
    </div>
  ),
}));

function makeProject(overrides: Partial<Project> = {}): Project {
  return {
    id: "project-local",
    name: "Local Project",
    rootPath: "C:/repo",
    remoteId: null,
    ...overrides,
  };
}

function makeRemote(overrides: Partial<RemoteConfig> = {}): RemoteConfig {
  return {
    id: "local",
    name: "Local",
    transport: "local",
    enabled: true,
    host: null,
    port: null,
    user: null,
    ...overrides,
  };
}

function makeSession(overrides: Partial<Session> = {}): Session {
  return {
    id: "session-1",
    name: "Session One",
    emoji: "AI",
    agent: "Codex",
    workdir: "C:/repo",
    projectId: "project-local",
    model: "gpt-5",
    status: "idle",
    preview: "Ready",
    messagesLoaded: true,
    pendingPrompts: [],
    messages: [],
    ...overrides,
  };
}

function makePane(sessionId: string): WorkspacePane {
  return {
    id: "pane-1",
    tabs: [{ id: `tab-${sessionId}`, kind: "session", sessionId }],
    activeTabId: `tab-${sessionId}`,
    activeSessionId: sessionId,
    viewMode: "session",
    lastSessionViewMode: "session",
    sourcePath: null,
  };
}

function makeDelegationSummary(
  overrides: Partial<DelegationSummary> = {},
): DelegationSummary {
  return {
    id: "delegation-1",
    parentSessionId: "session-1",
    childSessionId: "child-session-1",
    mode: "reviewer",
    status: "running",
    title: "Review this change",
    agent: "Codex",
    model: "gpt-5",
    writePolicy: { kind: "readOnly" },
    createdAt: "2026-05-08T10:00:00Z",
    startedAt: null,
    completedAt: null,
    result: null,
    reviewResultRequired: overrides.reviewResultRequired ?? false,
    ...overrides,
  };
}

function completedSpawnResult(): SpawnDelegationCommandResult {
  return {
    outcome: "completed",
    delegationId: "delegation-1",
    childSessionId: "child-session-1",
    delegation: makeDelegationSummary(),
    childSession: {
      id: "child-session-1",
      name: "Delegated reviewer",
      emoji: "AI",
      agent: "Codex",
      model: "gpt-5",
      status: "active",
      parentDelegationId: "delegation-1",
    },
    revision: 7,
    serverInstanceId: "server-1",
  };
}

function errorSpawnResult(message: string): SpawnDelegationCommandResult {
  return {
    outcome: "error",
    revision: null,
    serverInstanceId: null,
    error: {
      kind: "spawn-failed",
      name: "ApiRequestError",
      message,
      apiErrorKind: "request-failed",
      status: 409,
      restartRequired: null,
    },
  };
}

function renderSessionPaneView({
  session,
  draft,
  agentCommands = [],
  projects = [makeProject()],
  remotes = [makeRemote()],
  expectComposer = true,
  isStopping = false,
  pane,
  testRuns = [],
  nativeWait,
  awaitingVerification = false,
  delegationWaits = [],
  testRunWaits = [],
}: {
  session: Session;
  draft: string;
  agentCommands?: AgentCommand[];
  projects?: Project[];
  remotes?: RemoteConfig[];
  expectComposer?: boolean;
  isStopping?: boolean;
  pane?: WorkspacePane;
  testRuns?: TestRunSummary[];
  nativeWait?: SessionWaitView;
  awaitingVerification?: boolean;
  delegationWaits?: DelegationWaitRecord[];
  testRunWaits?: TestRunWaitRecord[];
}) {
  syncComposerSessionsStore({
    sessions: [session],
    draftsBySessionId: { [session.id]: draft },
    draftAttachmentsBySessionId: {},
  });

  const onDraftCommit = vi.fn();
  const onComposerError = vi.fn();
  const props: ComponentProps<typeof SessionPaneView> = {
    pane: pane ?? makePane(session.id),
    codexState: {},
    projectLookup: new Map(projects.map((project) => [project.id, project])),
    remoteLookup: new Map(remotes.map((remote) => [remote.id, remote])),
    delegationWaits,
    sessionLookup: new Map([[session.id, session]]),
    isActive: true,
    isLoading: false,
    isSending: false,
    isStopping,
    isKilling: false,
    isUpdating: false,
    isRefreshingModelOptions: false,
    modelOptionsError: null,
    agentCommands,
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
    onDraftCommit,
    onDraftAttachmentsAdd: vi.fn(),
    onDraftAttachmentRemove: vi.fn(),
    onComposerError,
    onSend: vi.fn(() => true),
    onCancelQueuedPrompt: vi.fn(),
    onApprovalDecision: vi.fn(),
    onUserInputSubmit: vi.fn(),
    onMcpElicitationSubmit: vi.fn(),
    onCodexAppRequestSubmit: vi.fn(),
    onStopSession: vi.fn(),
    onResumeSessionQueue: vi.fn(),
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

  const openTestRuns = vi.fn();
  const sessionWaitsMap: Record<string, SessionWaitView[]> = {};
  if (nativeWait) {
    sessionWaitsMap[session.id] = [nativeWait];
    if (awaitingVerification) {
      const { resume: _resume, ...registration } = nativeWait;
      sessionWaitsMap[session.id].unshift({
        ...registration,
        registration: "resumedAwaitingEvidence",
        delivery: "awaitingCondition",
        members: registration.members.map((member) => ({ ...member, awaitingRecord: true })),
      });
    }
  }
  for (const wait of delegationWaits) {
    (sessionWaitsMap[wait.parentSessionId] ??= []).push({
      waitId: wait.id,
      kind: "delegations",
      sessionId: wait.parentSessionId,
      mode: wait.mode,
      title: wait.title ?? null,
      createdAt: wait.createdAt,
      registration: "pending",
      members: wait.delegationIds.map((id) => ({
        id,
        origin: { kind: "local" as const },
        condition: "outstanding" as const,
        reason: "running",
      })),
      satisfiedCount: 0,
      attentionCount: 0,
      totalCount: wait.delegationIds.length,
      delivery: "awaitingCondition",
    });
  }
  for (const wait of testRunWaits) {
    (sessionWaitsMap[wait.sessionId] ??= []).push({
      waitId: wait.id,
      kind: "testRuns",
      sessionId: wait.sessionId,
      mode: wait.mode,
      title: wait.title ?? null,
      createdAt: wait.createdAt,
      registration: "pending",
      members: wait.runIds.map((id) => ({
        id,
        origin: { kind: "local" as const },
        condition: "outstanding" as const,
        reason: "running",
        verdict: "none" as const,
        evidence: "pending" as const,
        awaitingRecord: false,
      })),
      satisfiedCount: 0,
      attentionCount: 0,
      totalCount: wait.runIds.length,
      delivery: "awaitingCondition",
    });
  }
  const view = (runs: TestRunSummary[], waits = sessionWaitsMap) => (
    <SessionWaitsContext.Provider value={waits}>
      <TestRunsProvider snapshotReady runs={runs} waits={testRunWaits} open={openTestRuns}>
        <SessionPaneView {...props} />
      </TestRunsProvider>
    </SessionWaitsContext.Provider>
  );
  const rendered = render(view(testRuns));

  return {
    onComposerError,
    onDraftCommit,
    onStopSession: props.onStopSession,
    onResumeSessionQueue: props.onResumeSessionQueue,
    updateWait: (wait: SessionWaitView) => rendered.rerender(view(testRuns, { [session.id]: [wait] })),
    openTestRuns,
    rerenderRuns: (runs: TestRunSummary[]) => rendered.rerender(view(runs)),
    textarea: expectComposer
      ? (screen.getByLabelText(`Message ${session.name}`) as HTMLTextAreaElement)
      : null,
  };
}

async function selectComposerAction(
  label: "Delegate · Reviewer" | "Delegate · Explorer",
) {
  await clickAndSettle(
    screen.getByRole("button", { name: /Choose composer action, current:/ }),
  );
  await clickAndSettle(
    await screen.findByRole("menuitemradio", { name: label }),
  );
  return screen.getByRole("button", { name: label });
}

async function clickComposerDelegate(
  label: "Delegate · Reviewer" | "Delegate · Explorer" =
    "Delegate · Reviewer",
) {
  await clickAndSettle(await selectComposerAction(label));
}

describe("SessionPaneView composer delegation click-through", () => {
  let animationFrameSpies: Array<{ mockRestore: () => void }> = [];

  beforeEach(() => {
    spawnDelegationCommandMock.mockReset();
    resolveAgentCommandMock.mockReset();
    fetchFileMock.mockReset().mockResolvedValue({
      path: "src/main.rs",
      content: "fn main() {}\n",
      contentHash: "sha256:source-fixture",
      mtimeMs: 1,
      sizeBytes: 13,
      language: "rust",
    });
    resetSessionStoreForTesting();
    const {
      cancelAnimationFrameMock,
      requestAnimationFrameMock,
    } = createScheduledAnimationFrameMocks();
    animationFrameSpies = [
      vi
        .spyOn(window, "requestAnimationFrame")
        .mockImplementation(requestAnimationFrameMock),
      vi
        .spyOn(window, "cancelAnimationFrame")
        .mockImplementation(cancelAnimationFrameMock),
    ];
  });

  afterEach(() => {
    cleanup();
    act(() => {
      resetSessionStoreForTesting();
    });
    animationFrameSpies.forEach((spy) => spy.mockRestore());
    animationFrameSpies = [];
  });

  it.each(["Codex", "Kimi"] as const)("spawns a read-only %s reviewer and clears the draft on success", async agent => {
    const draft = "  Review\nthis change  ";
    const session = makeSession({ id: "session-parent", agent });
    spawnDelegationCommandMock.mockResolvedValue(completedSpawnResult());

    const { onComposerError, onDraftCommit, textarea } = renderSessionPaneView({
      session,
      draft,
    });

    expect(textarea!.value).toBe(draft);
    await clickComposerDelegate();

    await waitFor(() => {
      expect(spawnDelegationCommandMock).toHaveBeenCalledWith(
        "session-parent",
        {
          title: "Review this change",
          prompt: "Review\nthis change",
          agent,
          model: "gpt-5",
          mode: "reviewer",
          writePolicy: { kind: "readOnly" },
        } satisfies CreateDelegationRequest,
      );
    });
    await waitFor(() => {
      expect(textarea!.value).toBe("");
    });
    expect(onDraftCommit).toHaveBeenCalledWith("session-parent", "");
    expect(onComposerError).toHaveBeenCalledWith(null);
  });

  it("offers a read-only explorer for Cursor composer delegations", async () => {
    const session = makeSession({
      id: "session-parent",
      agent: "Cursor",
    });
    spawnDelegationCommandMock.mockResolvedValue(completedSpawnResult());

    renderSessionPaneView({
      session,
      draft: "Inspect the current change.",
    });

    await clickAndSettle(
      screen.getByRole("button", { name: /Choose composer action, current: Send/ }),
    );
    expect(
      screen.getByRole("menuitemradio", {
        name: "Delegate · Reviewer — requires Claude, Codex or Kimi",
      }),
    ).toBeDisabled();
    await clickAndSettle(
      screen.getByRole("menuitemradio", { name: "Delegate · Explorer" }),
    );
    await clickAndSettle(
      screen.getByRole("button", { name: "Delegate · Explorer" }),
    );

    await waitFor(() => {
      expect(spawnDelegationCommandMock).toHaveBeenCalledWith(
        "session-parent",
        expect.objectContaining({
          agent: "Cursor",
          mode: "explorer",
          writePolicy: { kind: "readOnly" },
        }),
      );
    });
  });

  it("offers an isolated-worktree explorer for OpenCode composer delegations", async () => {
    const session = makeSession({
      id: "session-parent",
      agent: "OpenCode",
    });
    spawnDelegationCommandMock.mockResolvedValue(completedSpawnResult());

    renderSessionPaneView({
      session,
      draft: "Inspect the current change.",
    });

    await clickComposerDelegate("Delegate · Explorer");

    await waitFor(() => {
      expect(spawnDelegationCommandMock).toHaveBeenCalledWith(
        "session-parent",
        expect.objectContaining({
          agent: "OpenCode",
          mode: "explorer",
          writePolicy: { kind: "isolatedWorktree", ownedPaths: [] },
        }),
      );
    });
  });

  it("passes command-owned isolated worktree defaults through to spawn", async () => {
    const session = makeSession({ id: "session-parent" });
    const reviewLocalCommand: AgentCommand = {
      kind: "promptTemplate",
      name: "review-code",
      description: "Review staged and unstaged changes.",
      content: "Review local changes.",
      source: ".claude/commands/review-code.md",
    };
    resolveAgentCommandMock.mockResolvedValue({
      name: "review-code",
      source: ".claude/commands/review-code.md",
      kind: "promptTemplate",
      visiblePrompt: "/review-code",
      expandedPrompt: "Review local changes.",
      title: "Review staged and unstaged changes.",
      delegation: {
        mode: "reviewer",
        title: "Review staged and unstaged changes.",
        writePolicy: { kind: "isolatedWorktree", ownedPaths: [] },
      },
    });
    spawnDelegationCommandMock.mockResolvedValue(completedSpawnResult());

    const { onDraftCommit, textarea } = renderSessionPaneView({
      session,
      draft: "/rev",
      agentCommands: [reviewLocalCommand],
    });

    expect(textarea!.value).toBe("/rev");
    expect(
      screen.getByRole("option", { name: /\/review-code/ }),
    ).toBeInTheDocument();

    await withVerifiedNoReactActWarnings(async () => {
      await clickComposerDelegate();

      await waitFor(() => {
        expect(resolveAgentCommandMock).toHaveBeenCalledWith(
          "session-parent",
          "review-code",
          {
            arguments: "",
            intent: "delegate",
          },
        );
      });
      await waitFor(() => {
        expect(spawnDelegationCommandMock).toHaveBeenCalledWith(
          "session-parent",
          {
            title: "Review staged and unstaged changes.",
            prompt: "Review local changes.",
            agent: "Codex",
            model: "gpt-5",
            mode: "reviewer",
            writePolicy: { kind: "isolatedWorktree", ownedPaths: [] },
          } satisfies CreateDelegationRequest,
        );
      });
      expect(onDraftCommit).toHaveBeenCalledWith("session-parent", "");
    });
  });

  it("preserves the draft and surfaces composer errors when spawning fails", async () => {
    const draft = "Review the failure path.";
    const session = makeSession({ id: "session-parent" });
    spawnDelegationCommandMock.mockResolvedValue(
      errorSpawnResult("Delegation spawn failed."),
    );

    const { onComposerError, onDraftCommit, textarea } = renderSessionPaneView({
      session,
      draft,
    });

    await clickComposerDelegate();

    await waitFor(() => {
      expect(spawnDelegationCommandMock).toHaveBeenCalledWith(
        "session-parent",
        expect.objectContaining({
          prompt: draft,
          mode: "reviewer",
          writePolicy: { kind: "readOnly" },
        }),
      );
    });
    await waitFor(() => {
      expect(onComposerError).toHaveBeenCalledWith(
        "Delegation spawn failed.",
      );
    });
    expect(textarea!.value).toBe(draft);
    expect(onDraftCommit).toHaveBeenCalledWith("session-parent", draft);
  });

  it("preserves the draft and skips spawn when delegation availability fails", async () => {
    const draft = "Review after project load.";
    const session = makeSession({
      id: "session-parent",
      projectId: "project-missing",
    });

    const { onComposerError, onDraftCommit, textarea } = renderSessionPaneView({
      session,
      draft,
      projects: [],
    });

    await clickComposerDelegate();

    expect(spawnDelegationCommandMock).not.toHaveBeenCalled();
    expect(onComposerError).toHaveBeenCalledWith(
      "Delegations are unavailable until the session project is loaded.",
    );
    expect(textarea!.value).toBe(draft);
    expect(onDraftCommit).toHaveBeenCalledWith("session-parent", draft);
  });

  it("hides composer controls for delegated child sessions while keeping transcript find available", async () => {
    const session = makeSession({
      id: "child-session-1",
      name: "Delegated reviewer",
      parentDelegationId: "delegation-1",
      messages: [
        {
          id: "message-1",
          type: "text",
          timestamp: "10:00:00",
          author: "assistant",
          text: "Review result",
        },
      ],
    });

    const { onDraftCommit } = renderSessionPaneView({
      session,
      draft: "This should not be editable here.",
      expectComposer: false,
    });
    await settleAsyncUi();

    expect(screen.queryByRole("button", { name: "Find" })).not.toBeInTheDocument();
    fireEvent.keyDown(window, { key: "f", ctrlKey: true });
    expect(screen.getByRole("search", { name: "Find in session" })).toBeInTheDocument();
    expect(screen.queryByLabelText(`Message ${session.name}`)).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Delegate" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Send" })).not.toBeInTheDocument();
    expect(onDraftCommit).not.toHaveBeenCalled();
  });

  it("keeps Stop and a running indicator for active delegated child sessions", async () => {
    const session = makeSession({
      id: "child-session-1",
      name: "Delegated reviewer",
      agent: "Codex",
      parentDelegationId: "delegation-1",
      status: "active",
      messages: [
        {
          id: "message-1",
          type: "text",
          timestamp: "10:00:00",
          author: "assistant",
          text: "Review in progress",
        },
      ],
    });

    const { onStopSession } = renderSessionPaneView({
      session,
      draft: "This should not be editable here.",
      expectComposer: false,
    });
    await settleAsyncUi();

    expect(screen.queryByRole("button", { name: "Find" })).not.toBeInTheDocument();
    fireEvent.keyDown(window, { key: "f", ctrlKey: true });
    expect(screen.getByRole("search", { name: "Find in session" })).toBeInTheDocument();
    const footer = document.querySelector<HTMLElement>(".delegated-child-footer")!;
    const footerStatus = within(footer).getByRole("status");
    expect(footerStatus).toHaveTextContent("Codex is running");
    expect(footerStatus.querySelector(".activity-spinner")).not.toBeNull();
    const strip = document.querySelector(".message-stack")?.nextElementSibling;
    expect(strip).toHaveClass("session-activity-strip");
    expect(strip).toHaveAttribute("data-state", "working");
    expect(screen.queryByLabelText(`Message ${session.name}`)).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Delegate" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Send" })).not.toBeInTheDocument();

    act(() => {
      screen.getByRole("button", { name: "Stop" }).click();
    });

    expect(onStopSession).toHaveBeenCalledWith("child-session-1");
  });

  it("offers Stop for an Idle delegated child waiting on its own delegation", async () => {
    const session = makeSession({
      id: "child-session-1",
      name: "Delegated worker",
      parentDelegationId: "delegation-1",
      status: "idle",
    });
    const { onStopSession } = renderSessionPaneView({
      session,
      draft: "",
      expectComposer: false,
      delegationWaits: [
        {
          id: "wait-child",
          parentSessionId: "child-session-1",
          delegationIds: ["delegation-grandchild"],
          mode: "all",
          createdAt: "2026-10-09T01:00:00Z",
        },
      ],
    });
    await settleAsyncUi();

    const footer = document.querySelector<HTMLElement>(".delegated-child-footer")!;
    expect(footer).not.toBeNull();
    act(() => {
      within(footer).getByRole("button", { name: "Stop" }).click();
    });

    expect(onStopSession).toHaveBeenCalledWith("child-session-1");
  });

  it.each([
    ["queued", "idle", false], ["unknown", "idle", false], ["started", "idle", false],
    ["stopped", "idle", false], ["unknown", "active", false], ["started", "active", false],
    ["started", "idle", true],
    ["queued", "error", false], ["unknown", "error", false],
  ] as const)(
    "shows the original result for a %s wait in an %s session (awaiting verification %s)",
    async (delivery, status, awaitingVerification) => {
      const session = makeSession({ id: "session-parent", status,
        ...(status === "active" ? { liveActivity: { prompt: "Current request" } } : {}),
      });
      const reason = delivery === "queued" ? "Queue write failed" : "Handoff uncertain";
      const { onStopSession } = renderSessionPaneView({
        session, draft: "", awaitingVerification,
        nativeWait: {
          waitId: "native-test", kind: "testRuns", sessionId: session.id, mode: "all",
          createdAt: "2026-10-09T01:00:00Z", registration: "consumed", delivery,
          members: [{ id: "test-result", origin: { kind: "local" }, condition: "satisfied", reason: "failed", verdict: "fail" }],
          satisfiedCount: 1, totalCount: 1, attentionCount: 0,
          resume: {
            milestone: "firstResume", promptId: "prompt-x",
            ...(delivery === "started" ? { disposition: "accepted", messageId: "accepted-x", turnGeneration: 8 } as const
              : delivery === "stopped" ? { disposition: "rejected" } as const
              : { disposition: delivery === "queued" ? "pending" : "ambiguous", reason } as const),
          },
        },
      });
      const report = screen.getByRole("tooltip");
      if (status === "active") {
        expect(report).toHaveTextContent("is working");
        expect(report).toHaveTextContent("Current request");
      }
      expect(report).toHaveTextContent(`Wait resume ${delivery}`);
      expect(report).toHaveTextContent("test-result (failed, verdict fail)");
      if (delivery === "queued" || delivery === "unknown") expect(report).toHaveTextContent(reason);
      if (delivery === "started") expect(report).toHaveTextContent("message accepted-x · turn 8");
      const stop = screen.queryByRole("button", { name: "Stop" });
      if (awaitingVerification) {
        expect(report).toHaveTextContent("is waiting for test runs");
        expect(report).toHaveTextContent("awaiting verification record");
      }
      if (delivery === "queued" || status === "active" || awaitingVerification) expect(stop).toBeEnabled();
      else expect(stop).not.toBeInTheDocument();
      if (delivery === "queued" && status === "error") {
        await act(async () => { stop!.click(); });
        expect(onStopSession).toHaveBeenCalledWith(session.id);
      }
    },
  );

  it("offers Resume for the exact unpaused report only after the host authorizes it", () => {
    const report = { id: "report", timestamp: "2026-10-09T01:00:00Z", text: "Wait finished" };
    const session = makeSession({
      queuePaused: false, sessionMutationStamp: 42,
      pendingPrompts: [{ ...report, id: "history" }, report],
      promptDeliveries: [
        { promptId: "history", disposition: "ambiguous", attempt: 1 },
        { promptId: report.id, disposition: "pending", attempt: 0 },
      ],
    });
    const pending: SessionWaitView = {
      waitId: "first", kind: "delegations", sessionId: session.id, mode: "all",
      createdAt: report.timestamp, registration: "consumed", delivery: "queued",
      members: [], totalCount: 0, attentionCount: 0, satisfiedCount: 0,
      resume: { milestone: "firstResume", promptId: report.id, disposition: "pending" },
    };
    const { onResumeSessionQueue, updateWait } = renderSessionPaneView({ session, draft: "", nativeWait: pending });
    const resume = () => screen.queryByRole("button", { name: "Resume wait result" });
    expect(resume()).toBeNull();
    const ready = { ...pending.resume!, canResume: true };
    updateWait({ ...pending, resume: { ...ready, promptId: "history" } });
    expect(resume()).toBeNull();
    updateWait({ ...pending, resume: ready });
    expect(screen.queryByText("The queue is paused")).toBeNull();
    expect(screen.getByRole("button", { name: "Stop" })).toBeEnabled();
    fireEvent.click(screen.getByRole("button", { name: "Resume wait result" }));
    expect(onResumeSessionQueue).toHaveBeenCalledExactlyOnceWith(session.id, {
      prompt: report, sessionMutationStamp: 42,
    });
    updateWait({ ...pending, resume: { ...ready, disposition: "handingOff" } });
    expect(resume()).toBeNull();
  });

  it("offers Stop for an Idle parent with a pending delegation wait and stops it", async () => {
    const session = makeSession({ id: "session-parent", status: "idle" });
    const { onStopSession } = renderSessionPaneView({
      session,
      draft: "",
      delegationWaits: [
        {
          id: "wait-1",
          parentSessionId: "session-parent",
          delegationIds: ["delegation-1"],
          mode: "all",
          createdAt: "2026-10-09T01:00:00Z",
          title: "Review fan-in",
        },
      ],
    });
    await settleAsyncUi();

    const stop = screen.getByRole("button", { name: "Stop" });
    expect(stop).toBeEnabled();
    act(() => {
      stop.click();
    });

    expect(onStopSession).toHaveBeenCalledWith("session-parent");
  });

  it("offers Stop while an idle root waits for provider capacity", async () => {
    const session = makeSession({
      id: "capacity-root",
      status: "idle",
      queuePaused: true,
      providerCapacityWaiting: true,
      preview: "Waiting: provider at capacity, retry 1/8 at 01:30",
    });
    const { onStopSession } = renderSessionPaneView({ session, draft: "" });
    await settleAsyncUi();

    const stop = screen.getByRole("button", { name: "Stop" });
    expect(stop).toBeEnabled();
    act(() => { stop.click(); });
    expect(onStopSession).toHaveBeenCalledWith("capacity-root");
  });

  it("offers Stop for an Idle session with a pending test-run wait and stops it", async () => {
    const session = makeSession({ id: "session-parent", status: "idle" });
    const { onStopSession } = renderSessionPaneView({
      session,
      draft: "",
      testRunWaits: [
        {
          id: "run-wait-1",
          sessionId: "session-parent",
          runIds: ["test-1"],
          mode: "all",
          createdAt: "2026-10-09T01:00:00Z",
          runs: [],
        },
      ],
    });
    await settleAsyncUi();

    act(() => {
      screen.getByRole("button", { name: "Stop" }).click();
    });

    expect(onStopSession).toHaveBeenCalledWith("session-parent");
  });

  it("offers no Stop for an Idle session without a pending wait of its own", async () => {
    const session = makeSession({ id: "session-parent", status: "idle" });
    renderSessionPaneView({
      session,
      draft: "",
      delegationWaits: [
        {
          id: "wait-other",
          parentSessionId: "session-other",
          delegationIds: ["delegation-other"],
          mode: "all",
          createdAt: "2026-10-09T01:00:00Z",
        },
      ],
      testRunWaits: [
        {
          id: "run-wait-other",
          sessionId: "session-other",
          runIds: ["test-other"],
          mode: "all",
          createdAt: "2026-10-09T01:00:00Z",
          runs: [],
        },
      ],
    });
    await settleAsyncUi();

    expect(screen.queryByRole("button", { name: "Stop" })).not.toBeInTheDocument();
  });

  it("places the test-run marker in the existing toolbar without changing strip adjacency", async () => {
    const session = makeSession();
    const context = renderSessionPaneView({ session, draft: "", testRuns: [makeTestRun({ ownerSessionId: session.id })] });
    await settleAsyncUi();
    const stack = document.querySelector(".message-stack")!;
    const strip = stack.nextElementSibling;
    const button = screen.getByRole("button", { name: "running tests · rust-tests" });
    expect(button.closest(".pane-view-strip")).not.toBeNull();
    expect(button.closest(".message-stack, .session-activity-strip")).toBeNull();
    expect(strip).toHaveClass("session-activity-strip");
    expect(strip?.nextElementSibling).toHaveClass("composer");
    button.focus();
    expect(button).toHaveFocus();
    fireEvent.click(button);
    expect(context.openTestRuns).toHaveBeenCalledWith(session.id);
    context.rerenderRuns([]);
    expect(screen.queryByRole("button", { name: "running tests · rust-tests" })).not.toBeInTheDocument();
    expect(stack.nextElementSibling).toBe(strip);
    expect(document.querySelector(".test-run-session-chrome")).toBeNull();
  });

  it("keeps a linked Test Runs scope visible and clearable without the session-mode footer", async () => {
    const session = makeSession();
    const pane: WorkspacePane = {
      ...makePane(session.id),
      tabs: [{ id: "tab-runs", kind: "testRuns", originSessionId: session.id, originProjectId: session.projectId, refreshToken: "one", filterSessionId: session.id }],
      activeTabId: "tab-runs", viewMode: "testRuns",
    };
    renderSessionPaneView({ session, draft: "", pane, expectComposer: false, testRuns: [
      makeTestRun({ ownerSessionId: session.id }),
      makeTestRun({ runId: "other-session-run", ownerSessionId: "other", notifySessionId: null }),
    ] });
    await settleAsyncUi();
    expect(screen.getByRole("heading", { name: "Test Runs" })).toBeInTheDocument();
    expect(screen.getByText(/Showing runs for/)).toHaveTextContent(session.name);
    expect(screen.getByText("test-one")).toBeInTheDocument();
    expect(screen.queryByText("other-session-run")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Show all runs" }));
    expect(screen.getByText("other-session-run")).toBeInTheDocument();
    expect(screen.queryByText(/Showing runs for/)).not.toBeInTheDocument();
    expect(screen.queryByRole("combobox", { name: "Session" })).not.toBeInTheDocument();
    expect(document.querySelector(".composer")).toBeNull();
    expect(screen.queryByText(/This tile is in/)).not.toBeInTheDocument();
  });

  it("hides delegated child footer on non-session tabs", async () => {
    const session = makeSession({
      id: "child-session-1",
      name: "Delegated reviewer",
      agent: "Codex",
      parentDelegationId: "delegation-1",
      status: "active",
      messages: [
        {
          id: "message-1",
          type: "text",
          timestamp: "10:00:00",
          author: "assistant",
          text: "Review in progress",
        },
      ],
    });
    const pane: WorkspacePane = {
      ...makePane(session.id),
      tabs: [
        { id: "tab-child-session", kind: "session", sessionId: session.id },
        {
          id: "tab-source",
          kind: "source",
          path: "src/main.rs",
          originSessionId: session.id,
          originProjectId: session.projectId,
        },
      ],
      activeTabId: "tab-source",
      viewMode: "source",
      sourcePath: "src/main.rs",
    };

    renderSessionPaneView({
      session,
      draft: "This should not be editable here.",
      expectComposer: false,
      pane,
    });
    await settleAsyncUi();

    expect(fetchFileMock).toHaveBeenCalledWith("src/main.rs", {
      projectId: session.projectId,
      sessionId: session.id,
    });
    expect(screen.getByTestId("source-panel")).toHaveAttribute(
      "data-file-path",
      "src/main.rs",
    );
    expect(screen.getByTestId("source-panel")).toHaveAttribute(
      "data-file-status",
      "ready",
    );
    expect(screen.getByTestId("source-panel")).toHaveTextContent("fn main() {}");
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Stop" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Send" })).not.toBeInTheDocument();
  });

  it("keeps shifted pane boundary navigation active outside session transcripts", async () => {
    const session = makeSession({
      hasNewerHistory: true,
      hasOlderHistory: true,
      messageCount: 12_000,
      messagesLoaded: false,
    });
    const pane: WorkspacePane = {
      ...makePane(session.id),
      tabs: [
        { id: "tab-session", kind: "session", sessionId: session.id },
        {
          id: "tab-source",
          kind: "source",
          path: "src/main.rs",
          originSessionId: session.id,
          originProjectId: session.projectId,
        },
      ],
      activeTabId: "tab-source",
      viewMode: "source",
      sourcePath: "src/main.rs",
    };

    const historyDemands = vi.fn();
    const removeHistoryDemandListener = addSessionHistoryPageDemandListener(
      historyDemands,
    );
    try {
      renderSessionPaneView({
        session,
        draft: "",
        expectComposer: false,
        pane,
      });
      await settleAsyncUi();

      const sourcePanel = screen.getByTestId("source-panel");
      const messageStack = sourcePanel.closest(".message-stack");
      expect(messageStack).toBeInstanceOf(HTMLElement);
      const scrollTo = vi.fn();
      Object.defineProperty(messageStack, "scrollTo", {
        configurable: true,
        value: scrollTo,
      });
      expect(
        fireEvent.keyDown(sourcePanel, {
          key: "PageUp",
          shiftKey: true,
        }),
      ).toBe(false);
      expect(scrollTo).toHaveBeenCalledWith({ behavior: "auto", top: 0 });
      expect(historyDemands).not.toHaveBeenCalled();
    } finally {
      removeHistoryDemandListener();
    }
  });
});
