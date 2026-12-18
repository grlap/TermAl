import { ALL_SESSION_HOSTS } from "./session-host-filter";
import { startActivityAnimationVisibility } from "./activity-animation-visibility";
import {
  startTransition,
  useCallback,
  useDeferredValue,
  useEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type DragEvent as ReactDragEvent,
  type PointerEvent as ReactPointerEvent,
} from "react";
import { isDialogBackdropDismissMouseDown } from "./dialog-backdrop-dismiss";
import { TestRunsProvider } from "./test-runs-context";
import { SessionWaitsContext } from "./session-waits-context";
import { runningRunsByOwner } from "./test-runs";
import { openTestRunsInWorkspaceState } from "./workspace";
import { DialogCloseIcon } from "./message-card-icons";
import type { KimiApprovalMode, OpenCodeApprovalMode } from "./types";
import {
  deleteProject,
  fetchGitDiff,
  fetchGitStatus,
  fetchState,
  pauseOrchestratorInstance,
  resumeOrchestratorInstance,
  stopOrchestratorInstance,
  type DelegationWaitRecord,
  type GitDiffRequestPayload,
  type GitDiffSection,
  type OpenPathOptions,
  type StateResponse,
  updateAppSettings,
} from "./api";
import { isBackendUnavailableError } from "./api-request";
import { AgentIcon } from "./agent-icon";
import {
  createSessionModelHint,
  describeProjectScope,
  resolveControlPanelWorkspaceRoot,
  resolveRemoteConfig,
  remoteBadgeLabel,
  CLAUDE_EFFORT_OPTIONS,
  CODEX_REASONING_EFFORT_OPTIONS,
  type ComboboxOption,
} from "./session-model-utils";

import {
  ThemePreferencesPanel,
  AppearancePreferencesPanel,
  MarkdownPreferencesPanel,
  RemotePreferencesPanel,
  ClaudeApprovalsPreferencesPanel,
  CodexPromptPreferencesPanel,
  CURSOR_MODE_OPTIONS,
  GEMINI_APPROVAL_OPTIONS,
} from "./preferences-panels";
import { ThemedCombobox } from "./preferences/themed-combobox";
import { SettingsDialogShell } from "./preferences/SettingsDialogShell";
import { SettingsTabBar } from "./preferences/SettingsTabBar";
import type { PreferencesTabId } from "./preferences/preferences-tabs";
import { resolveStandaloneControlPanelDockWidthRatio } from "./control-panel-layout";
import {
  getActiveWorkspacePaneTab,
  getWorkspaceSplitResizeBounds,
  resolveControlSurfaceSectionIdForWorkspaceTab,
  resolveWorkspaceTabProjectId,
  workspaceContainsOnlyControlPanel,
} from "./workspace-queries";
import {
  buildControlSurfaceSessionListEntries,
  buildControlSurfaceSessionListState,
  createControlPanelSectionLauncherTab,
  formatSessionOrchestratorGroupName,
} from "./control-surface-state";
import {
  collectGitDiffPreviewRefreshes,
  collectRestoredGitDiffDocumentContentRefreshes,
} from "./git-diff-refresh";
import {
  BACKEND_UNAVAILABLE_ISSUE_DETAIL,
  type BackendConnectionState,
} from "./backend-connection";
import { createInitialWorkspaceBootstrap } from "./initial-workspace-bootstrap";
import { useAppPreferencesState } from "./app-preferences-state";
import { useAppWorkspaceLayout } from "./app-workspace-layout";
import { useAppLiveState } from "./app-live-state";
import { TranscriptRepairAuthority } from "./transcript-repair-authority";
import { type SessionHydrationTarget } from "./app-live-state-types";
import { useAppSessionActions } from "./app-session-actions";
import { type ActionStateClassifierContext } from "./app-session-actions-types";
import { useAppDragResize } from "./app-drag-resize";
import {
  beginSessionPaneScrollPositionMigration,
  migrateSessionPaneScrollPosition,
  type PaneScrollPositionsByPane,
} from "./pane-scroll-position-migration";
import { useAppDialogState } from "./app-dialog-state";
import { useAppWorkspaceActions } from "./app-workspace-actions";
import { useAppControlPanelState } from "./app-control-panel-state";
import { useLastActiveSessionDocumentTitle } from "./browser-session-title";
import { AppControlSurface } from "./AppControlSurface";
import { useWorkspaceRenameEditor } from "./panels/use-workspace-rename-editor";
import { AppDialogs } from "./AppDialogs";
import { appTestHooks } from "./app-test-hooks";
import { ProjectListSection } from "./ProjectListSection";
import { ALL_PROJECTS_FILTER_ID } from "./project-filters";
import { EmptyState } from "./EmptyState";
import { WorkspaceNodeView } from "./WorkspaceNodeView";

import {
  LOCAL_REMOTE_ID,
  createBuiltinLocalRemote,
  isLocalRemoteId,
  remoteConnectionLabel,
  remoteDisplayName,
  resolveProjectRemoteId,
} from "./remotes";
import {
  ControlPanelConnectionIndicator,
  ThemeModeToggle,
} from "./workspace-shell-controls";
import type { RuntimeAction } from "./runtime-action-button";
import { OrchestratorRuntimeActionButton } from "./OrchestratorRuntimeActionButton";
import type {
  ControlPanelSectionId,
  ControlPanelSurfaceHandle,
} from "./panels/ControlPanelSurface";
import { FileSystemPanel } from "./panels/FileSystemPanel";
import { GitStatusPanel } from "./panels/GitStatusPanel";
import { OrchestratorTemplateLibraryPanel } from "./panels/OrchestratorTemplateLibraryPanel";
import { OrchestratorTemplatesPanel } from "./panels/OrchestratorTemplatesPanel";
import { pruneTerminalPanelHistory } from "./panels/TerminalPanel";
import {
  buildSessionListSearchResultFromIndex,
  buildSessionSearchIndex,
  type SessionListSearchResult,
} from "./session-find";
import type {
  AgentReadiness,
  AgentType,
  ApprovalPolicy,
  ClaudeApprovalMode,
  ClaudeEffortLevel,
  CodexReasoningEffort,
  CodexState,
  CursorMode,
  DiffMessage,
  ExhaustiveValueCoverage,
  GeminiApprovalMode,
  Message,
  PendingPrompt,
  OrchestratorInstance,
  Project,
  RemoteConfig,
  SandboxMode,
  Session,
} from "./types";
import {
  activatePane,
  closeWorkspaceTab,
  CONTROL_SURFACE_KINDS,
  dockControlPanelAtWorkspaceEdge,
  ensureControlPanelInWorkspaceState,
  findNearestControlSurfacePaneId,
  findNearestSessionPaneId,
  getSplitRatio,
  openCanvasInWorkspaceState,
  openDiffPreviewInWorkspaceState,
  openFilesystemInWorkspaceState,
  openGitStatusInWorkspaceState,
  openInstructionDebuggerInWorkspaceState,
  openOrchestratorCanvasInWorkspaceState,
  openOrchestratorListInWorkspaceState,
  openProjectListInWorkspaceState,
  openSessionInWorkspaceState,
  openSessionListInWorkspaceState,
  openSourceInWorkspaceState,
  openTerminalInWorkspaceState,
  placeDraggedTab,
  placeExternalTab,
  reconcileWorkspaceState,
  removeCanvasSessionCard,
  rescopeControlSurfacePane,
  setCanvasZoom,
  setPaneSourcePath,
  setPaneViewMode,
  splitPane,
  updateGitDiffPreviewTabInWorkspaceState,
  updateSplitRatio,
  upsertCanvasSessionCard,
} from "./workspace";
import {
  DEFAULT_CONTROL_PANEL_DOCK_WIDTH_RATIO,
  type SessionPaneViewMode,
  type TabDropPlacement,
  type WorkspaceState,
} from "./workspace-types";
import {
  ensureWorkspaceViewId,
  type ControlPanelSide,
} from "./workspace-storage";
import { attachSessionDragData, readSessionDragData } from "./session-drag";
import {
  MARKDOWN_STYLES,
  MARKDOWN_THEMES,
  STYLES,
  THEMES,
  clampDensityPreference,
  clampEditorFontSizePreference,
  clampFontSizePreference,
  type DiagramLook,
  type DiagramPalette,
  type DiagramThemeOverrideMode,
  type MarkdownStyleId,
  type MarkdownThemeId,
  type StyleId,
  type ThemeId,
} from "./themes";
import type { MonacoAppearance } from "./monaco";
import {
  countSessionsByFilter,
  filterSessionsByListFilter,
  type SessionListFilter,
} from "./session-list-filter";
import {
  TAB_DRAG_CHANNEL_NAME,
  attachWorkspaceTabDragData,
  createWorkspaceTabDrag,
  isWorkspaceTabDragChannelMessage,
  readWorkspaceTabDragData,
  type WorkspaceTabDrag,
  type WorkspaceTabDragChannelMessage,
} from "./tab-drag";
import {
  clamp,
  buildGitDiffPreviewRequestKey,
  getErrorMessage,
  isHexColorDark,
  pendingGitDiffPreviewChangeType,
  pendingGitDiffPreviewSummary,
  primaryModifierLabel,
  pruneSessionFlags,
  readNavigatorOnline,
  releaseDraftAttachments,
  type DraftImageAttachment,
  type SessionAgentCommandMap,
  type SessionFlagMap,
} from "./app-utils";
import {
  CREATE_SESSION_WORKSPACE_ID,
  NEW_SESSION_AGENT_OPTIONS,
  NEW_SESSION_AGENT_OPTIONS_EXHAUSTIVE,
  PENDING_KILL_CLOSE_DELAY_MS,
  PENDING_SESSION_RENAME_CLOSE_DELAY_MS,
  TAB_DRAG_STALE_TIMEOUT_MS,
  type OrchestratorRuntimeAction,
  type PendingSessionRename,
  type SessionConversationItem,
  type SessionErrorMap,
  type SessionNoticeMap,
  type StandaloneControlSurfaceViewState,
} from "./app-shell-internals";

export default function App() {
  useEffect(() => startActivityAnimationVisibility(document.documentElement), []);
  const [workspaceViewId] = useState(() => ensureWorkspaceViewId());
  const [projects, setProjects] = useState<Project[]>([]);
  const [sessions, setSessions] = useState<Session[]>([]);
  const [orchestrators, setOrchestrators] = useState<OrchestratorInstance[]>(
    [],
  );
  const [delegationWaits, setDelegationWaits] = useState<
    DelegationWaitRecord[]
  >([]);
  const [delegationChildSessionIds, setDelegationChildSessionIds] = useState<
    Set<string>
  >(() => new Set());
  const [
    pendingEngramMcpRevocationSessionIds,
    setPendingEngramMcpRevocationSessionIds,
  ] = useState<Set<string>>(() => new Set());
  const [codexState, setCodexState] = useState<CodexState>({});
  const [agentReadiness, setAgentReadiness] = useState<AgentReadiness[]>([]);
  const initialWorkspaceBootstrapRef = useRef<ReturnType<
    typeof createInitialWorkspaceBootstrap
  > | null>(null);
  if (!initialWorkspaceBootstrapRef.current) {
    initialWorkspaceBootstrapRef.current =
      createInitialWorkspaceBootstrap(workspaceViewId);
  }
  const initialWorkspaceBootstrap = initialWorkspaceBootstrapRef.current!;
  const [controlPanelSide, setControlPanelSide] = useState<ControlPanelSide>(
    initialWorkspaceBootstrap.controlPanelSide,
  );
  const [workspace, setWorkspace] = useState<WorkspaceState>(
    initialWorkspaceBootstrap.workspace,
  );
  const [, setDraftsBySessionId] = useState<Record<string, string>>({});
  const [draftAttachmentsBySessionId, setDraftAttachmentsBySessionId] =
    useState<Record<string, DraftImageAttachment[]>>({});
  const [newSessionAgent, setNewSessionAgent] = useState<AgentType>("Codex");
  const lastNewSessionAgentSyncedSessionIdRef = useRef<string | null>(null);
  const [isLoading, setIsLoading] = useState(true);
  const [hasAdoptedStateSnapshot, setHasAdoptedStateSnapshot] = useState(false);
  const [isCreating, setIsCreating] = useState(false);
  const [sendingSessionIds, setSendingSessionIds] = useState<SessionFlagMap>(
    {},
  );
  const [stoppingSessionIds, setStoppingSessionIds] = useState<SessionFlagMap>(
    {},
  );
  const [pendingOrchestratorActionById, setPendingOrchestratorActionById] =
    useState<Record<string, OrchestratorRuntimeAction | undefined>>({});
  const [killingSessionIds, setKillingSessionIds] = useState<SessionFlagMap>(
    {},
  );
  const [killRevealSessionId, setKillRevealSessionId] = useState<string | null>(
    null,
  );
  const [pendingKillSessionId, setPendingKillSessionId] = useState<
    string | null
  >(null);
  const [pendingSessionRename, setPendingSessionRename] =
    useState<PendingSessionRename | null>(null);
  const [updatingSessionIds, setUpdatingSessionIds] = useState<SessionFlagMap>(
    {},
  );
  const [refreshingSessionModelOptionIds, setRefreshingSessionModelOptionIds] =
    useState<SessionFlagMap>({});
  const [sessionModelOptionErrors, setSessionModelOptionErrors] =
    useState<SessionErrorMap>({});
  const [agentCommandsBySessionId, setAgentCommandsBySessionId] =
    useState<SessionAgentCommandMap>({});
  const [
    refreshingAgentCommandSessionIds,
    setRefreshingAgentCommandSessionIds,
  ] = useState<SessionFlagMap>({});
  const [agentCommandErrors, setAgentCommandErrors] = useState<SessionErrorMap>(
    {},
  );
  const [sessionSettingNotices, setSessionSettingNotices] =
    useState<SessionNoticeMap>({});
  const [requestError, setRequestError] = useState<string | null>(null);
  const [
    backendInlineRequestErrorMessage,
    setBackendInlineRequestErrorMessage,
  ] = useState<string | null>(null);
  const [backendConnectionIssueDetail, setBackendConnectionIssueDetail] =
    useState<string | null>(null);
  const initialBackendConnectionState: BackendConnectionState =
    readNavigatorOnline() ? "connecting" : "offline";
  const [remoteTransportStatuses, setRemoteTransportStatuses] = useState<NonNullable<StateResponse["remoteTransportStatuses"]>>([]);
  const [backendConnectionState, setBackendConnectionStateRaw] =
    useState<BackendConnectionState>(initialBackendConnectionState);
  const backendConnectionStateRef = useRef<BackendConnectionState>(
    initialBackendConnectionState,
  );
  const setBackendConnectionState = useCallback(
    (next: BackendConnectionState, explicitRetry = false) => {
      if (backendConnectionStateRef.current === "output-limited" && next !== "output-limited" && !explicitRetry) return;
      if (backendConnectionStateRef.current === next) {
        return;
      }

      // Write the ref eagerly so same-tick online/offline handlers observe the
      // next connection state before React commits.
      backendConnectionStateRef.current = next;
      appTestHooks?.onBackendConnectionStateChange?.(next);
      setBackendConnectionStateRaw(next);
    },
    [],
  );
  const [sessionListFilter, setSessionListFilter] =
    useState<SessionListFilter>("all");
  const [sessionListSearchQuery, setSessionListSearchQuery] = useState("");
  const [sessionListHost, setSessionListHost] = useState(ALL_SESSION_HOSTS);
  const [selectedProjectId, setSelectedProjectId] = useState<string>(
    ALL_PROJECTS_FILTER_ID,
  );
  const [newProjectRootPath, setNewProjectRootPath] = useState("");
  const [newProjectRemoteId, setNewProjectRemoteId] =
    useState<string>(LOCAL_REMOTE_ID);
  const [isCreatingProject, setIsCreatingProject] = useState(false);
  const {
    themeId,
    setThemeId,
    lightThemeId,
    setLightThemeId,
    darkThemeId,
    setDarkThemeId,
    themeMode,
    setThemeMode,
    effectiveThemeKind,
    themeSessionOverride,
    toggleThemeKind,
    returnToAuto,
    styleId,
    setStyleId,
    markdownThemeId,
    setMarkdownThemeId,
    markdownStyleId,
    setMarkdownStyleId,
    diagramThemeOverrideMode,
    setDiagramThemeOverrideMode,
    diagramLook,
    setDiagramLook,
    diagramPalette,
    setDiagramPalette,
    fontSizePx,
    setFontSizePx,
    editorFontSizePx,
    setEditorFontSizePx,
    densityPercent,
    setDensityPercent,
    defaultCodexSandboxMode,
    setDefaultCodexSandboxMode,
    defaultCodexApprovalPolicy,
    setDefaultCodexApprovalPolicy,
    defaultCodexModel,
    setDefaultCodexModel,
    defaultClaudeModel,
    setDefaultClaudeModel,
    defaultCursorModel,
    setDefaultCursorModel,
    defaultGeminiModel,
    defaultKimiModel,
    setDefaultGeminiModel,
    defaultGeminiEffort,
    setDefaultGeminiEffort,
    setDefaultKimiModel,
    defaultKimiApprovalMode,
    setDefaultKimiApprovalMode,
    defaultKimiEffort,
    setDefaultKimiEffort,
    defaultOpenCodeModel,
    defaultOpenCodeApprovalMode,
    setDefaultOpenCodeApprovalMode,
    setDefaultOpenCodeModel,
    defaultCodexReasoningEffort,
    setDefaultCodexReasoningEffort,
    defaultClaudeApprovalMode,
    setDefaultClaudeApprovalMode,
    defaultClaudeEffort,
    setDefaultClaudeEffort,
    defaultCursorMode,
    setDefaultCursorMode,
    defaultGeminiApprovalMode,
    setDefaultGeminiApprovalMode,
    remoteConfigs,
    setRemoteConfigs,
    telegramConfig,
    setTelegramConfig,
    engramHostSettings,
    setEngramHostSettings,
  } = useAppPreferencesState(initialWorkspaceBootstrap);
  const [isCreateSessionOpen, setIsCreateSessionOpen] = useState(false);
  const [createSessionPaneId, setCreateSessionPaneId] = useState<string | null>(
    null,
  );
  const [createSessionProjectId, setCreateSessionProjectId] = useState<string>(
    CREATE_SESSION_WORKSPACE_ID,
  );
  const [isCreateProjectOpen, setIsCreateProjectOpen] = useState(false);
  const [controlPanelFilesystemRoot, setControlPanelFilesystemRoot] = useState<
    string | null
  >(null);
  const [controlPanelGitWorkdir, setControlPanelGitWorkdir] = useState<
    string | null
  >(null);
  const [controlPanelGitStatusCount, setControlPanelGitStatusCount] =
    useState(0);
  const [
    standaloneControlSurfaceViewStateByTabId,
    setStandaloneControlSurfaceViewStateByTabId,
  ] = useState<Record<string, StandaloneControlSurfaceViewState>>({});
  const [
    collapsedSessionOrchestratorIdsBySurfaceId,
    setCollapsedSessionOrchestratorIdsBySurfaceId,
  ] = useState<Record<string, string[]>>({});
  const [pendingScrollToBottomRequest, setPendingScrollToBottomRequest] =
    useState<{
      reattach?: boolean;
      sessionId: string;
      token: number;
    } | null>(null);
  function requestSessionBottomFollow(sessionId: string) {
    setPendingScrollToBottomRequest({
      reattach: true,
      sessionId,
      token: Date.now() + Math.random(),
    });
  }
  const [windowId] = useState(() => crypto.randomUUID());
  const gitDiffPreviewRefreshVersionsRef = useRef<Map<string, number>>(
    new Map(),
  );
  const pendingGitDiffDocumentContentRestoreKeysRef = useRef<Set<string>>(
    new Set(),
  );
  const attemptedGitDiffDocumentContentRestoreKeysRef = useRef<Set<string>>(
    new Set(),
  );
  const backendInlineRequestErrorMessageRef = useRef<string | null>(null);
  // Draft handlers own this ref and publish composer-store updates from it.
  // Mirroring committed React state back here can overwrite newer imperative writes.
  const draftsRef = useRef<Record<string, string>>({});
  const draftAttachmentsRef = useRef<Record<string, DraftImageAttachment[]>>(
    {},
  );
  const isMountedRef = useRef(true);
  const geminiApprovalSaveRef = useRef<Promise<void> | null>(null);
  // Self-chained safety-net poll (see the sendMessage path). A previous
  // implementation used `setInterval`, which stacks overlapping fires when
  // a slow `/api/state` response exceeds the interval â€” on large transcripts
  // that caused the backend to be hit by multiple concurrent full-state
  // serializations. The current implementation delegates to
  // `startActivePromptPoll`, which chains `setTimeout` so the next poll is
  // only scheduled after the previous one completes and enforces a
  // deadline-based hard cap. The ref holds the cancel function so both
  // unmount cleanup and the "new prompt replaces prior poll" path in
  // `handleSend` can stop an in-progress chain.
  const activePromptPollCancelRef = useRef<(() => void) | null>(null);
  const activePromptPollSessionIdRef = useRef<string | null>(null);
  const sessionListSearchInputRef = useRef<HTMLInputElement>(null);
  const confirmedUnknownModelSendsRef = useRef<Set<string>>(new Set());
  const refreshingSessionModelOptionIdsRef = useRef<SessionFlagMap>({});
  const configuringClonedSessionIdsRef = useRef<SessionFlagMap>({});
  const refreshingAgentCommandSessionIdsRef = useRef<SessionFlagMap>({});
  const controlPanelSurfaceRef = useRef<ControlPanelSurfaceHandle | null>(null);
  const lastDerivedControlPanelFilesystemRootRef = useRef<string | null>(null);
  const lastDerivedControlPanelGitWorkdirRef = useRef<string | null>(null);
  const [sessionAuthority] = useState(() => new TranscriptRepairAuthority({
    publish: setSessions,
    drafts: () => draftsRef.current,
    attachments: () => draftAttachmentsRef.current,
  }));
  const sessionsRef = sessionAuthority.sessionsRef;
  const workspaceRef = useRef(workspace);
  const codexStateRef = useRef(codexState);
  const agentReadinessRef = useRef(agentReadiness);
  const projectsRef = useRef(projects);
  const orchestratorsRef = useRef(orchestrators);
  const delegationWaitsRef = useRef(delegationWaits);
  const latestStateRevisionRef = useRef<number | null>(null);
  // The revision a `stateDiff` may build on: minted only by a complete
  // adoption of a server-marked full state or an applied diff, voided by
  // partial writers (app-live-state-diff.ts).
  const stateDiffBaselineRevisionRef = useRef<number | null>(null);
  // The `serverInstanceId` the client last adopted, plus every
  // non-empty instance id this tab has already accepted. Different ids are
  // only accepted on explicit restart-recovery paths; a different
  // already-seen id is a late response from an old process and must not roll
  // the UI back.
  // Updated in lockstep with `latestStateRevisionRef` inside
  // `adoptState` / `adoptCreatedSessionResponse` / `adoptFetchedSession`.
  // The set is intentionally tab-lifetime scoped: even thousands of
  // dev-server restarts are only tens of KB, and retaining every adopted id
  // lets late old-process responses stay recognizable without eviction races.
  const lastSeenServerInstanceIdRef = useRef<string | null>(null);
  const seenServerInstanceIdsRef = useRef<Set<string>>(new Set());
  const actionStateClassifierContextRef =
    useRef<ActionStateClassifierContext>({
      getSnapshot: () => ({
        revision: latestStateRevisionRef.current,
        serverInstanceId: lastSeenServerInstanceIdRef.current,
        projects: projectsRef.current,
        sessions: sessionsRef.current,
      }),
    });
  // Populated by the live-state hook's transport useEffect on
  // mount and reset to a no-op on cleanup. App.tsx owns the ref
  // identity because `reportRequestError` and
  // `handleRetryBackendConnection` (which invoke these) are
  // declared before the hook is called.
  const requestBackendReconnectRef = useRef<() => void>(() => {});
  const requestActionRecoveryResyncRef = useRef<
    (options?: {
      openSessionId?: string;
      paneId?: string | null;
      allowUnknownServerInstance?: boolean;
      sseReconnectRequestId?: number;
    }) => void
  >(() => {});
  const paneShouldStickToBottomRef = useRef<
    Record<string, boolean | undefined>
  >({});
  const paneScrollPositionsRef = useRef<PaneScrollPositionsByPane>({});
  const beginSessionTabScrollPositionMigration = useCallback(
    ({
      sessionId,
      sourcePaneId,
      targetPaneId,
    }: {
      sessionId: string;
      sourcePaneId: string;
      targetPaneId: string;
    }) =>
      beginSessionPaneScrollPositionMigration({
        paneShouldStickToBottom: paneShouldStickToBottomRef.current,
        paneScrollPositions: paneScrollPositionsRef.current,
        sessionId,
        sourcePaneId,
        targetPaneId,
      }),
    [],
  );
  const migrateSessionTabScrollPosition = useCallback(
    ({
      sessionId,
      sourcePaneId,
      targetPaneId,
    }: {
      sessionId: string;
      sourcePaneId: string;
      targetPaneId: string;
    }) =>
      migrateSessionPaneScrollPosition({
        paneShouldStickToBottom: paneShouldStickToBottomRef.current,
        paneScrollPositions: paneScrollPositionsRef.current,
        sessionId,
        sourcePaneId,
        targetPaneId,
      }),
    [],
  );
  const paneContentSignaturesRef = useRef<
    Record<string, Record<string, string>>
  >({});
  const paneMessageContentSignaturesRef = useRef<
    Record<string, Record<string, string>>
  >({});

  const projectLookup = useMemo(
    () => new Map(projects.map((project) => [project.id, project])),
    [projects],
  );
  const agentReadinessByAgent = useMemo(
    () => new Map(agentReadiness.map((entry) => [entry.agent, entry])),
    [agentReadiness],
  );
  const sessionLookup = useMemo(
    () => new Map(sessions.map((session) => [session.id, session])),
    [sessions],
  );
  const paneLookup = useMemo(
    () => new Map(workspace.panes.map((pane) => [pane.id, pane])),
    [workspace.panes],
  );
  const activePane =
    workspace.panes.find((pane) => pane.id === workspace.activePaneId) ??
    workspace.panes[0] ??
    null;
  const activeSession = activePane?.activeSessionId
    ? (sessionLookup.get(activePane.activeSessionId) ?? null)
    : null;
  const activeWorkspaceTab = activePane
    ? getActiveWorkspacePaneTab(activePane)
    : null;
  const activeBrowserTitleSession =
    activeWorkspaceTab?.kind === "session"
      ? (sessionLookup.get(activeWorkspaceTab.sessionId) ?? null)
      : null;
  const activeTranscriptSessionId =
    activePane?.viewMode === "session" ? (activeSession?.id ?? null) : null;
  const visibleSessionHydrationTargets = useMemo<
    readonly SessionHydrationTarget[]
  >(
    () =>
      workspace.panes.flatMap((pane) => {
        const activeTab =
          pane.tabs.find((tab) => tab.id === pane.activeTabId) ??
          pane.tabs[0] ??
          null;
        if (activeTab?.kind !== "session") {
          return [];
        }

        const session = sessionLookup.get(activeTab.sessionId);
        return session
          ? [
              {
                id: session.id,
                messagesLoaded: session.messagesLoaded,
              },
            ]
          : [];
      }),
    [sessionLookup, workspace.panes],
  );
  const openSessionIds = useMemo(
    () =>
      new Set(
        workspace.panes.flatMap((pane) =>
          pane.tabs.flatMap((tab) =>
            tab.kind === "session" ? [tab.sessionId] : [],
          ),
        ),
      ),
    [workspace.panes],
  );
  const workspaceHasOnlyControlPanel = useMemo(
    () => workspaceContainsOnlyControlPanel(workspace),
    [workspace],
  );
  const workspaceHasControlPanelTab = useMemo(
    () =>
      workspace.panes.some((pane) =>
        pane.tabs.some((tab) => tab.kind === "controlPanel"),
      ),
    [workspace.panes],
  );
  const workspaceShowsInlineControlPanelStatus = useMemo(
    () =>
      workspace.panes.some((pane) => {
        const activeTab =
          pane.tabs.find((tab) => tab.id === pane.activeTabId) ??
          pane.tabs[0] ??
          null;
        return (
          activeTab?.kind === "controlPanel" ||
          activeTab?.kind === "orchestratorList" ||
          activeTab?.kind === "sessionList" ||
          activeTab?.kind === "projectList"
        );
      }),
    [workspace.panes],
  );
  function setBackendInlineRequestError(message: string | null) {
    if (backendInlineRequestErrorMessageRef.current === message) {
      return;
    }

    backendInlineRequestErrorMessageRef.current = message;
    setBackendInlineRequestErrorMessage(message);
  }

  useEffect(() => {
    if (requestError === null) {
      setBackendInlineRequestError(null);
    }
  }, [requestError]);
  const controlPanelInlineIssueDetail = backendConnectionIssueDetail;
  const requestErrorShownInline =
    requestError !== null &&
    workspaceShowsInlineControlPanelStatus &&
    backendInlineRequestErrorMessage !== null &&
    requestError === backendInlineRequestErrorMessage;

  function reportRequestError(
    error: unknown,
    options?: {
      message?: string;
    },
  ) {
    const message =
      options?.message ??
      (typeof error === "string" ? error : getErrorMessage(error));
    setRequestError(message);
    if (typeof error === "string" || !isBackendUnavailableError(error)) {
      setBackendInlineRequestError(null);
      return;
    }

    if (!readNavigatorOnline()) {
      // Preserve the inline error marker so clearRecoveredBackendRequestError
      // can match and clear the requestError when the browser reconnects.
      setBackendInlineRequestError(message);
      setBackendConnectionIssueDetail(null);
      setBackendConnectionState("offline");
      return;
    }

    // Incompatible backend serving HTML â€” show the restart instruction in the
    // request error toast but do not trigger auto-reconnect since the backend
    // IS reachable and reconnect success would immediately clear the guidance.
    // The toast is NOT cleared by transport-level recovery (SSE open, state
    // adoption) because those cannot prove the specific incompatible route is
    // fixed. It clears when the exact route that raised it succeeds (e.g.
    // workspace layout re-fetch via workspaceLayoutRestartErrorMessageRef),
    // through page reload (real TermAl restart), the next successful user
    // action (which calls setRequestError(null)), or a new error overwriting
    // it.
    if (error.restartRequired) {
      setBackendInlineRequestError(null);
      return;
    }

    setBackendInlineRequestError(message);
    setBackendConnectionIssueDetail(BACKEND_UNAVAILABLE_ISSUE_DETAIL);
    // Do NOT mutate backendConnectionState here. The connection badge reflects
    // the SSE transport state, and a one-off action 502 does not mean the SSE
    // stream is down. Mutating it to "reconnecting" would leave a permanent
    // badge because the action-recovery resync only clears error text â€” only
    // EventSource.onopen / confirmReconnectRecoveryFromLiveEvent restore
    // "connected", and those won't fire when the stream never went down.
    //
    // The inline request error + issue detail are enough to surface the error.
    // The action-recovery probe will clear both on success.
    requestActionRecoveryResyncRef.current();
  }

  const clearRecoveredBackendRequestError = useCallback(() => {
    const inlineRequestErrorMessage =
      backendInlineRequestErrorMessageRef.current;
    if (inlineRequestErrorMessage === null) {
      return;
    }

    setRequestError((current) =>
      current === inlineRequestErrorMessage ? null : current,
    );
    setBackendInlineRequestError(null);
  }, []);

  function handleRetryBackendConnection() {
    if (!readNavigatorOnline()) {
      return;
    }

    setBackendConnectionIssueDetail(null);
    clearRecoveredBackendRequestError();
    setBackendConnectionState(
      latestStateRevisionRef.current === null ? "connecting" : "reconnecting",
      true,
    );
    requestBackendReconnectRef.current();
  }

  const {
    isWorkspaceLayoutReady,
    workspaceLayoutStorageError,
    isWorkspaceLayoutRetrying,
    retryWorkspaceLayoutStorage,
    workspaceSummaries,
    workspaceSummariesRef,
    setWorkspaceSummaries,
    isWorkspacesListLoading,
    workspacesListError,
    deletingWorkspaceIds,
    ignoreFetchedWorkspaceLayoutRef,
    workspaceLayoutLoadPendingRef,
    pendingWorkspaceLayoutSaveRef,
    flushWorkspaceLayoutSaveRef,
    refreshWorkspaceSummaries,
    flushPendingWorkspaceLayoutSave,
    handleOpenWorkspaceHere,
    handleOpenNewWorkspaceHere,
    handleOpenNewWorkspaceWindow,
    handleDeleteWorkspace,
    handleRenameWorkspace,
  } = useAppWorkspaceLayout({
    workspaceViewId,
    workspace,
    setWorkspace,
    sessions,
    sessionsRef,
    isSessionStateReady: hasAdoptedStateSnapshot,
    controlPanelSide,
    setControlPanelSide,
    preferences: {
      lightThemeId,
      darkThemeId,
      themeMode,
      styleId,
      markdownThemeId,
      markdownStyleId,
      diagramThemeOverrideMode,
      diagramLook,
      diagramPalette,
      fontSizePx,
      editorFontSizePx,
      densityPercent,
    },
    setPreferences: {
      setThemeId,
      setLightThemeId,
      setDarkThemeId,
      setThemeMode,
      setStyleId,
      setMarkdownThemeId,
      setMarkdownStyleId,
      setDiagramThemeOverrideMode,
      setDiagramLook,
      setDiagramPalette,
      setFontSizePx,
      setEditorFontSizePx,
      setDensityPercent,
    },
    setRequestError,
    isMountedRef,
    reportRequestError,
    applyControlPanelLayout,
  });
  // Workspaces cannot be a standalone launcher tab, so only one
  // WorkspacesPanel can mount. The editor lives here so a dock-side
  // move that remounts AppControlSurface keeps pending/failed state.
  // App unmount is the cleanup boundary; this is not reload-durable.
  const workspaceRenameEditor = useWorkspaceRenameEditor({
    onRenameWorkspace: handleRenameWorkspace,
  });

  useLastActiveSessionDocumentTitle(
    activeBrowserTitleSession?.name,
    workspaceSummaries.find((summary) => summary.id === workspaceViewId)?.label,
  );

  const {
    adoptState,
    testRuns,
    testRunOverview,
    testRunActivities,
    testRunViewRevision,
    testRunWaits,
    sessionWaits,
    testRunWaitFailures,
    dismissTestRunWaitFailure,
    adoptCreatedSessionResponse,
    syncPreferencesFromState,
    clearHydrationMismatchSessionIds,
    hydratedSessionIdsRef,
    hydratingSessionIdsRef,
    forceAdoptNextStateEventRef,
    forceSseReconnect,
    workspaceFilesChangedEvent,
    workspaceFilesChangedEventBufferRef,
    workspaceFilesChangedEventFlushTimeoutRef,
    resetWorkspaceFilesChangedEventGate,
  } = useAppLiveState({
    onRemoteTransportStatuses: setRemoteTransportStatuses,
    sessionAuthority,
    adoptionRefs: {
      isMountedRef,
      latestStateRevisionRef,
      stateDiffBaselineRevisionRef,
      lastSeenServerInstanceIdRef,
      seenServerInstanceIdsRef,
      sessionsRef,
      draftsBySessionIdRef: draftsRef,
      draftAttachmentsBySessionIdRef: draftAttachmentsRef,
      codexStateRef,
      agentReadinessRef,
      projectsRef,
      orchestratorsRef,
      delegationWaitsRef,
      workspaceSummariesRef,
      refreshingAgentCommandSessionIdsRef,
      confirmedUnknownModelSendsRef,
      activePromptPollCancelRef,
      activePromptPollSessionIdRef,
    },
    stateSetters: {
      setWorkspace,
      setCodexState,
      setAgentReadiness,
      setProjects,
      setOrchestrators,
      setDelegationWaits,
      setDelegationChildSessionIds,
      setPendingEngramMcpRevocationSessionIds,
      setWorkspaceSummaries,
      setDraftsBySessionId,
      setDraftAttachmentsBySessionId,
      setSendingSessionIds,
      setStoppingSessionIds,
      setKillingSessionIds,
      setKillRevealSessionId,
      setPendingKillSessionId,
      setPendingSessionRename,
      setUpdatingSessionIds,
      setAgentCommandsBySessionId,
      setRefreshingAgentCommandSessionIds,
      setAgentCommandErrors,
      setSessionSettingNotices,
      setSelectedProjectId,
      setIsLoading,
      setHasAdoptedStateSnapshot,
      setBackendConnectionIssueDetail,
      setBackendConnectionState,
    },
    preferenceSetters: {
      setDefaultCodexModel,
      setDefaultCodexSandboxMode,
      setDefaultCodexApprovalPolicy,
      setDefaultClaudeModel,
      setDefaultCursorModel,
      setDefaultGeminiModel,
      setDefaultGeminiApprovalMode,
      setDefaultGeminiEffort,
      setDefaultKimiModel,
      setDefaultKimiApprovalMode,
      setDefaultKimiEffort,
      setDefaultOpenCodeModel,
      setDefaultOpenCodeApprovalMode,
      setDefaultCodexReasoningEffort,
      setDefaultClaudeApprovalMode,
      setDefaultClaudeEffort,
      setRemoteConfigs,
      setTelegramConfig,
      setEngramHostSettings,
    },
    applyControlPanelLayout,
    clearRecoveredBackendRequestError,
    reportRequestError,
    requestBackendReconnectRef,
    requestActionRecoveryResyncRef,
    activeSession,
    activeTranscriptSessionId,
    visibleSessionHydrationTargets,
  });
  // One index of each session's running owned launcher work, shared by the
  // docked and standalone Sessions lists.
  const testRunsByOwner = useMemo(() => testRunOverview
    ? new Map(Object.entries(testRunActivities)) : runningRunsByOwner(testRuns), [testRuns, testRunOverview, testRunActivities]);

  const selectedProject =
    selectedProjectId === ALL_PROJECTS_FILTER_ID
      ? null
      : (projectLookup.get(selectedProjectId) ?? null);
  const newProjectUsesLocalRemote = isLocalRemoteId(newProjectRemoteId);
  const {
    handleSend,
    handleDraftAttachmentsAdd,
    handleDraftAttachmentRemove,
    handleNewSession,
    handleCloneSessionFromExisting,
    handleCreateProject,
    handlePickProjectRoot,
    handleApprovalDecision,
    handleUserInputSubmit,
    handleMcpElicitationSubmit,
    handleCodexAppRequestSubmit,
    handleCancelQueuedPrompt,
    handleResumeSessionQueue,
    handleStopSession,
    executeKillSession,
    handleRenameSession,
    handleSessionSettingsChange,
    handleRefreshSessionModelOptions,
    handleForkCodexThread,
    handleArchiveCodexThread,
    handleUnarchiveCodexThread,
    handleCompactCodexThread,
    handleRollbackCodexThread,
    handleRefreshAgentCommands,
    handleCreateConversationMarker,
    handleDeleteConversationMarker,
  } = useAppSessionActions({
    sessionAuthority,
    lookups: {
      sessionLookup,
      projectLookup,
      agentReadinessByAgent,
      activeSession,
      workspace,
    },
    newProjectRootPath,
    newProjectRemoteId,
    newProjectUsesLocalRemote,
    defaults: {
      defaultCodexModel,
      defaultClaudeApprovalMode,
      defaultClaudeEffort,
      defaultClaudeModel,
      defaultCursorModel,
      defaultCursorMode,
      defaultGeminiModel,
      defaultKimiModel,
      defaultKimiApprovalMode,
      defaultOpenCodeModel,
      defaultOpenCodeApprovalMode,
    },
    refs: {
      isMountedRef,
      latestStateRevisionRef,
      stateDiffBaselineRevisionRef,
      lastSeenServerInstanceIdRef,
      sessionsRef,
      actionStateClassifierContextRef,
      draftsBySessionIdRef: draftsRef,
      draftAttachmentsBySessionIdRef: draftAttachmentsRef,
      confirmedUnknownModelSendsRef,
      activePromptPollCancelRef,
      activePromptPollSessionIdRef,
      refreshingSessionModelOptionIdsRef,
      configuringClonedSessionIdsRef,
      refreshingAgentCommandSessionIdsRef,
    },
    setters: {
      setWorkspace,
      setRequestError,
      setIsCreating,
      setSendingSessionIds,
      setDraftsBySessionId,
      setDraftAttachmentsBySessionId,
      setIsCreatingProject,
      setNewProjectRootPath,
      setNewProjectRemoteId,
      setSelectedProjectId,
      setStoppingSessionIds,
      setKillingSessionIds,
      setUpdatingSessionIds,
      setSessionSettingNotices,
      setRefreshingSessionModelOptionIds,
      setSessionModelOptionErrors,
      setAgentCommandsBySessionId,
      setRefreshingAgentCommandSessionIds,
      setAgentCommandErrors,
    },
    adoptState,
    adoptCreatedSessionResponse,
    clearHydrationMismatchSessionIds,
    applyControlPanelLayout,
    reportRequestError,
    requestActionRecoveryResync: (options) =>
      requestActionRecoveryResyncRef.current(options),
    requestSessionBottomFollow,
    forceSseReconnect,
  });
  const {
    isSettingsOpen,
    setIsSettingsOpen,
    settingsTab,
    setSettingsTab,
    pendingKillSession,
    pendingKillPopoverStyle,
    pendingKillPopoverRef,
    pendingKillConfirmButtonRef,
    handleKillSession,
    confirmKillSession,
    clearPendingKillCloseTimeout,
    schedulePendingKillConfirmationClose,
    closePendingKillConfirmation,
    pendingSessionRenameSession,
    pendingSessionRenameDraft,
    setPendingSessionRenameDraft,
    pendingSessionRoleDraft,
    setPendingSessionRoleDraft,
    pendingSessionRenameValue,
    isPendingSessionRenameSubmitting,
    isPendingSessionRenameCreating,
    isPendingSessionRenameKilling,
    pendingSessionRenameStyle,
    pendingSessionRenamePopoverRef,
    pendingSessionRenameInputRef,
    handleSessionRenameRequest,
    confirmSessionRename,
    handlePendingSessionRenameNew,
    handlePendingSessionRenameKill,
    clearPendingSessionRenameCloseTimeout,
    schedulePendingSessionRenameClose,
    closePendingSessionRename,
    openCreateSessionDialog,
    openCreateProjectDialog,
  } = useAppDialogState({
    selectedProjectId,
    activeSession,
    workspaceActivePaneId: workspace.activePaneId,
    projectLookup,
    sessionLookup,
    updatingSessionIds,
    killingSessionIds,
    isCreating,
    killRevealSessionId,
    setKillRevealSessionId,
    pendingKillSessionId,
    setPendingKillSessionId,
    pendingSessionRename,
    setPendingSessionRename,
    setIsCreateSessionOpen,
    setCreateSessionPaneId,
    setCreateSessionProjectId,
    setIsCreateProjectOpen,
    setNewProjectRemoteId,
    clearRequestError: () => setRequestError(null),
    executeKillSession,
    handleRenameSession,
    handleCloneSessionFromExisting,
  });
  const {
    remoteLookup,
    localRemoteConfig,
    enabledProjectRemotes,
    newProjectSelectedRemote,
    createProjectRemoteOptions,
    createSessionSelectedProject,
    createSessionWorkspaceProject,
    createSessionEffectiveProject,
    createSessionSelectedRemote,
    createSessionProjectOptions,
    controlPanelProjectOptions,
    createSessionProjectHint,
    createSessionUsesRemoteProject,
    createSessionProjectSelectionError,
    createSessionAgentReadiness,
    createSessionBlocked,
    projectScopedSessions,
    controlPanelContextSession,
    controlPanelSessionId,
    sessionFilterCounts,
    sessionWorkingBreakdown,
    hasSessionListSearch,
    sessionListSearchResults,
    filteredSessions,
    projectSessionCounts,
  } = useAppControlPanelState({
    remoteConfigs,
    activeSession,
    selectedProject,
    selectedProjectId,
    projects,
    sessions,
    projectLookup,
    paneLookup,
    sessionLookup,
    workspace,
    newProjectRemoteId,
    setNewProjectRemoteId,
    createSessionProjectId,
    setCreateSessionProjectId,
    newSessionAgent,
    agentReadinessByAgent,
    sessionListFilter,
    sessionListSearchQuery,
    testRunsByOwner,
    controlPanelFilesystemRoot,
    setControlPanelFilesystemRoot,
    controlPanelGitWorkdir,
    setControlPanelGitWorkdir,
    setControlPanelGitStatusCount,
    lastDerivedControlPanelFilesystemRootRef,
    lastDerivedControlPanelGitWorkdirRef,
  });
  const {
    handleCreateSessionDialogSubmit,
    handleSidebarSessionClick,
    handleOpenConversationFromDiff,
    handleInsertReviewIntoPrompt,
    handleScrollToBottomRequestHandled,
    handlePaneActivate,
    handlePaneTabSelect,
    handleCloseTab,
    handleSplitPane,
    handleDraftChange,
    handlePaneViewModeChange,
    handlePaneSourcePathChange,
    handleOpenSourceTab,
    handleOpenMailboxTab,
    handleOpenResponseBoardTab,
    handleSetResponseBoardWorkspaceState,
    handleOpenWorkTab,
    handleOpenDiffPreviewTab,
    handleOpenGitStatusDiffPreviewTab,
    handleOpenFilesystemTab,
    handleOpenGitStatusTab,
    handleOpenTerminalTab,
    handleOpenSessionListTab,
    handleOpenProjectListTab,
    handleOpenCanvasTab,
    handleOpenOrchestratorListTab,
    handleOpenOrchestratorCanvasTab,
    handleUpsertCanvasSessionCard,
    handleRemoveCanvasSessionCard,
    handleSetCanvasZoom,
    handleOrchestratorStateUpdated,
    handleOrchestratorRuntimeAction,
    handleOpenInstructionDebuggerTab,
    handleProjectMenuStartSession,
    handleProjectMenuRemoveProject,
  } = useAppWorkspaceActions({
    workspace,
    workspaceRef,
    paneLookup,
    sessionLookup,
    projectLookup,
    isMountedRef,
    gitDiffPreviewRefreshVersionsRef,
    attemptedGitDiffDocumentContentRestoreKeysRef,
    newSessionAgent,
    createSessionPaneId,
    createSessionProjectId,
    closePendingSessionRename,
    setKillRevealSessionId,
    setSelectedProjectId,
    setWorkspace,
    setStandaloneControlSurfaceViewStateByTabId,
    setDraftsBySessionId,
    draftsBySessionIdRef: draftsRef,
    draftAttachmentsBySessionIdRef: draftAttachmentsRef,
    setPendingScrollToBottomRequest,
    setRequestError,
    setPendingOrchestratorActionById,
    setIsCreateSessionOpen,
    applyControlPanelLayout,
    beginSessionTabScrollPositionMigration,
    migrateSessionTabScrollPosition,
    reportRequestError,
    adoptState,
    handleNewSession,
    openCreateSessionDialog,
  });
  const activeTheme = THEMES.find((theme) => theme.id === themeId) ?? THEMES[0];
  const activeStyle = STYLES.find((style) => style.id === styleId) ?? STYLES[0];
  const activeMarkdownTheme =
    MARKDOWN_THEMES.find((theme) => theme.id === markdownThemeId) ??
    MARKDOWN_THEMES[0];
  const activeMarkdownStyle =
    MARKDOWN_STYLES.find((style) => style.id === markdownStyleId) ??
    MARKDOWN_STYLES[0];
  const editorAppearance: MonacoAppearance = isHexColorDark(
    activeTheme.swatches[0],
  )
    ? "dark"
    : "light";
  function focusSessionListSearch(selectAll = false) {
    controlPanelSurfaceRef.current?.selectSection("sessions");
    window.requestAnimationFrame(() => {
      const input = sessionListSearchInputRef.current;
      if (!input) {
        return;
      }

      input.focus();
      if (selectAll) {
        input.select();
      }
    });
  }

  function applyControlPanelLayout(
    nextWorkspace: WorkspaceState,
    side: "left" | "right" = controlPanelSide,
  ) {
    const preferredControlPanelWidthRatio =
      workspaceHasOnlyControlPanel &&
      !workspaceContainsOnlyControlPanel(nextWorkspace)
        ? resolveStandaloneControlPanelDockWidthRatio(
            DEFAULT_CONTROL_PANEL_DOCK_WIDTH_RATIO,
          )
        : null;

    return dockControlPanelAtWorkspaceEdge(
      ensureControlPanelInWorkspaceState(nextWorkspace),
      side,
      preferredControlPanelWidthRatio,
    );
  }

  const {
    activeDraggedTab,
    getKnownWorkspaceTabDrag,
    handleSplitResizeStart,
    handleTabDragStart,
    handleTabDragEnd,
    handleControlPanelLauncherDragStart,
    handleControlPanelLauncherDragEnd,
    handleTabDrop,
  } = useAppDragResize({
    windowId,
    workspace,
    paneLookup,
    controlPanelSide,
    setControlPanelSide,
    setWorkspace,
    applyControlPanelLayout,
    workspaceLayoutLoadPendingRef,
    ignoreFetchedWorkspaceLayoutRef,
    beginSessionTabScrollPositionMigration,
    migrateSessionTabScrollPosition,
  });

  async function persistAppPreferences(payload: {
    defaultCodexModel?: string;
    defaultCodexSandboxMode?: SandboxMode;
    defaultCodexApprovalPolicy?: ApprovalPolicy;
    defaultClaudeModel?: string;
    defaultCursorModel?: string;
    defaultGeminiModel?: string;
    defaultGeminiApprovalMode?: GeminiApprovalMode;
    defaultGeminiEffort?: string;
    defaultKimiModel?: string;
    defaultKimiApprovalMode?: KimiApprovalMode;
    defaultKimiEffort?: string;
    defaultOpenCodeModel?: string;
    defaultOpenCodeApprovalMode?: OpenCodeApprovalMode;
    defaultCodexReasoningEffort?: CodexReasoningEffort;
    defaultClaudeApprovalMode?: ClaudeApprovalMode;
    defaultClaudeEffort?: ClaudeEffortLevel;
    remotes?: RemoteConfig[];
  }) {
    try {
      const state = await updateAppSettings(payload);
      if (!isMountedRef.current) {
        return;
      }
      const adopted = adoptState(state);
      if (!adopted) {
        requestActionRecoveryResyncRef.current({
          allowUnknownServerInstance: true,
        });
        return;
      }
      setRequestError(null);
    } catch (error) {
      if (!isMountedRef.current) {
        return;
      }
      reportRequestError(error);
      try {
        const state = await fetchState();
        if (!isMountedRef.current) {
          return;
        }
        adoptState(state, {
          allowUnknownServerInstance: isBackendUnavailableError(error),
        });
      } catch {
        // Keep the optimistic selection until the next successful sync.
      }
    }
  }

  function handleDefaultCodexReasoningEffortChange(
    nextValue: CodexReasoningEffort,
  ) {
    if (nextValue === defaultCodexReasoningEffort) {
      return;
    }

    setDefaultCodexReasoningEffort(nextValue);
    void persistAppPreferences({ defaultCodexReasoningEffort: nextValue });
  }

  function handleDefaultCodexSandboxModeChange(nextValue: SandboxMode) {
    if (nextValue === defaultCodexSandboxMode) {
      return;
    }

    setDefaultCodexSandboxMode(nextValue);
    void persistAppPreferences({ defaultCodexSandboxMode: nextValue });
  }

  function handleDefaultCodexApprovalPolicyChange(
    nextValue: ApprovalPolicy,
  ) {
    if (nextValue === defaultCodexApprovalPolicy) {
      return;
    }

    setDefaultCodexApprovalPolicy(nextValue);
    void persistAppPreferences({ defaultCodexApprovalPolicy: nextValue });
  }

  function handleDefaultCodexModelChange(nextValue: string) {
    if (nextValue === defaultCodexModel) {
      return;
    }

    setDefaultCodexModel(nextValue);
    void persistAppPreferences({ defaultCodexModel: nextValue });
  }

  function handleDefaultClaudeModelChange(nextValue: string) {
    if (nextValue === defaultClaudeModel) {
      return;
    }

    setDefaultClaudeModel(nextValue);
    void persistAppPreferences({ defaultClaudeModel: nextValue });
  }

  function handleDefaultCursorModelChange(nextValue: string) {
    if (nextValue === defaultCursorModel) {
      return;
    }

    setDefaultCursorModel(nextValue);
    void persistAppPreferences({ defaultCursorModel: nextValue });
  }

  function handleDefaultGeminiApprovalModeChange(nextValue: GeminiApprovalMode) {
    const save = () => persistAppPreferences({ defaultGeminiApprovalMode: nextValue });
    const previousSave = geminiApprovalSaveRef.current;
    // The host may handle overlapping requests in a different order from the selections.
    geminiApprovalSaveRef.current = previousSave ? previousSave.then(save, save) : save();
  }

  function handleDefaultGeminiEffortChange(nextValue: string) {
    setDefaultGeminiEffort(nextValue);
    void persistAppPreferences({ defaultGeminiEffort: nextValue });
  }

  function handleDefaultGeminiModelChange(nextValue: string) {
    if (nextValue === defaultGeminiModel) {
      return;
    }

    setDefaultGeminiModel(nextValue);
    void persistAppPreferences({ defaultGeminiModel: nextValue });
  }

  function handleDefaultOpenCodeModelChange(nextValue: string) {
    if (nextValue === defaultOpenCodeModel) {
      return;
    }

    setDefaultOpenCodeModel(nextValue);
    void persistAppPreferences({ defaultOpenCodeModel: nextValue });
  }

  function handleDefaultKimiModelChange(nextValue: string) {
    if (nextValue === defaultKimiModel) return;
    setDefaultKimiModel(nextValue);
    void persistAppPreferences({ defaultKimiModel: nextValue });
  }

  function handleDefaultKimiApprovalModeChange(nextValue: KimiApprovalMode) {
    setDefaultKimiApprovalMode(nextValue);
    void persistAppPreferences({ defaultKimiApprovalMode: nextValue });
  }

  function handleDefaultKimiEffortChange(nextValue: string) {
    setDefaultKimiEffort(nextValue);
    void persistAppPreferences({ defaultKimiEffort: nextValue });
  }

  function handleDefaultOpenCodeApprovalModeChange(nextValue: OpenCodeApprovalMode) {
    setDefaultOpenCodeApprovalMode(nextValue);
    void persistAppPreferences({ defaultOpenCodeApprovalMode: nextValue });
  }

  function handleDefaultClaudeApprovalModeChange(
    nextValue: ClaudeApprovalMode,
  ) {
    if (nextValue === defaultClaudeApprovalMode) {
      return;
    }

    setDefaultClaudeApprovalMode(nextValue);
    void persistAppPreferences({ defaultClaudeApprovalMode: nextValue });
  }

  function handleDefaultClaudeEffortChange(nextValue: ClaudeEffortLevel) {
    if (nextValue === defaultClaudeEffort) {
      return;
    }

    setDefaultClaudeEffort(nextValue);
    void persistAppPreferences({ defaultClaudeEffort: nextValue });
  }

  useEffect(() => {
    function handleBrowserOnline() {
      // Keep reconnect decisions in sync with the same ref-backed state path
      // that all backend connection transitions use.
      const currentConnectionState = backendConnectionStateRef.current;
      if (currentConnectionState === "output-limited") return;
      const shouldRequestReconnect = currentConnectionState !== "connected";
      if (shouldRequestReconnect) {
        setBackendConnectionState(
          latestStateRevisionRef.current === null
            ? "connecting"
            : "reconnecting",
        );
      }
      setBackendConnectionIssueDetail(null);
      clearRecoveredBackendRequestError();
      if (shouldRequestReconnect) {
        requestBackendReconnectRef.current();
      }
    }

    function handleBrowserOffline() {
      if (backendConnectionStateRef.current === "output-limited") return;
      setBackendConnectionState("offline");
      setBackendConnectionIssueDetail(null);
      clearRecoveredBackendRequestError();
    }

    window.addEventListener("online", handleBrowserOnline);
    window.addEventListener("offline", handleBrowserOffline);
    return () => {
      window.removeEventListener("online", handleBrowserOnline);
      window.removeEventListener("offline", handleBrowserOffline);
    };
  }, [clearRecoveredBackendRequestError, setBackendConnectionState]);

  useEffect(() => {
    if (selectedProjectId === ALL_PROJECTS_FILTER_ID) {
      return;
    }

    if (projects.some((project) => project.id === selectedProjectId)) {
      return;
    }

    if (
      activeSession?.projectId &&
      projects.some((project) => project.id === activeSession.projectId)
    ) {
      setSelectedProjectId(activeSession.projectId);
      return;
    }

    setSelectedProjectId(projects[0]?.id ?? ALL_PROJECTS_FILTER_ID);
  }, [activeSession?.projectId, projects, selectedProjectId]);

  useEffect(() => {
    const openStandaloneControlSurfaceTabIds = new Set(
      workspace.panes.flatMap((pane) =>
        pane.tabs
          .filter(
            (tab) =>
              CONTROL_SURFACE_KINDS.has(tab.kind) &&
              tab.kind !== "controlPanel",
          )
          .map((tab) => tab.id),
      ),
    );
    if (
      Object.keys(standaloneControlSurfaceViewStateByTabId).every((tabId) =>
        openStandaloneControlSurfaceTabIds.has(tabId),
      )
    ) {
      return;
    }

    setStandaloneControlSurfaceViewStateByTabId((current) => {
      let changed = false;
      const next: Record<string, StandaloneControlSurfaceViewState> = {};
      for (const [tabId, state] of Object.entries(current)) {
        if (openStandaloneControlSurfaceTabIds.has(tabId)) {
          next[tabId] = state;
        } else {
          changed = true;
        }
      }
      return changed ? next : current;
    });
  }, [standaloneControlSurfaceViewStateByTabId, workspace.panes]);

  useEffect(() => {
    const validSurfaceIds = new Set(
      workspace.panes.flatMap((pane) => {
        const surfaceIds = [pane.id];
        for (const tab of pane.tabs) {
          const sectionId = resolveControlSurfaceSectionIdForWorkspaceTab(tab);
          if (sectionId) {
            surfaceIds.push(`${pane.id}-${sectionId}`);
          }
        }
        return surfaceIds;
      }),
    );
    if (
      Object.keys(collapsedSessionOrchestratorIdsBySurfaceId).every(
        (surfaceId) => validSurfaceIds.has(surfaceId),
      )
    ) {
      return;
    }

    setCollapsedSessionOrchestratorIdsBySurfaceId((current) => {
      let changed = false;
      const next: Record<string, string[]> = {};
      for (const [surfaceId, orchestratorIds] of Object.entries(current)) {
        if (validSurfaceIds.has(surfaceId)) {
          next[surfaceId] = orchestratorIds;
        } else {
          changed = true;
        }
      }
      return changed ? next : current;
    });
  }, [collapsedSessionOrchestratorIdsBySurfaceId, workspace.panes]);

  useEffect(() => {
    if (!activeSession) {
      lastNewSessionAgentSyncedSessionIdRef.current = null;
      return;
    }

    if (lastNewSessionAgentSyncedSessionIdRef.current === activeSession.id) {
      return;
    }

    lastNewSessionAgentSyncedSessionIdRef.current = activeSession.id;
    setNewSessionAgent((current) =>
      current === activeSession.agent ? current : activeSession.agent,
    );
  }, [activeSession?.agent, activeSession?.id]);


  useEffect(() => {
    workspaceRef.current = workspace;
  }, [workspace]);

  const terminalTabIds = useMemo(
    () =>
      workspace.panes.flatMap((pane) =>
        pane.tabs.flatMap((tab) => (tab.kind === "terminal" ? [tab.id] : [])),
      ),
    [workspace.panes],
  );
  // Sort before joining so that tab drag-drop reorders do not re-fire the
  // prune effect: the effect cares about membership, not order.
  const terminalTabIdsKey = useMemo(
    () => terminalTabIds.slice().sort().join("\0"),
    [terminalTabIds],
  );

  // `terminalTabIds` is intentionally read from closure without being listed
  // in the dep array: the membership-based `terminalTabIdsKey` is the
  // source of truth for when this effect should re-run, and listing both
  // would fire it on every reorder even though nothing about membership
  // changed.
  useEffect(() => {
    pruneTerminalPanelHistory(terminalTabIds);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [terminalTabIdsKey]);

  useEffect(() => {
    const activeGitDiffRequestKeys = new Set(
      workspace.panes.flatMap((pane) =>
        pane.tabs.flatMap((tab) =>
          tab.kind === "diffPreview" && tab.gitDiffRequestKey
            ? [tab.gitDiffRequestKey]
            : [],
        ),
      ),
    );

    // Keep refresh versions monotonic for the browser process lifetime. A
    // closed diff tab can be reopened with the same request key before an old
    // fetch resolves; deleting the version here would let that stale response
    // look current.
    for (const requestKey of Array.from(
      pendingGitDiffDocumentContentRestoreKeysRef.current,
    )) {
      if (!activeGitDiffRequestKeys.has(requestKey)) {
        pendingGitDiffDocumentContentRestoreKeysRef.current.delete(requestKey);
      }
    }
    for (const requestKey of Array.from(
      attemptedGitDiffDocumentContentRestoreKeysRef.current,
    )) {
      if (!activeGitDiffRequestKeys.has(requestKey)) {
        attemptedGitDiffDocumentContentRestoreKeysRef.current.delete(
          requestKey,
        );
      }
    }
  }, [workspace.panes]);

  useEffect(() => {
    codexStateRef.current = codexState;
    agentReadinessRef.current = agentReadiness;
    projectsRef.current = projects;
    orchestratorsRef.current = orchestrators;
    delegationWaitsRef.current = delegationWaits;
  }, [agentReadiness, codexState, delegationWaits, orchestrators, projects]);

  useEffect(() => {
    draftAttachmentsRef.current = draftAttachmentsBySessionId;
  }, [draftAttachmentsBySessionId]);

  // Re-fetch Git diff preview tabs restored from persisted workspace layout
  // without `documentContent`. Layout hydration can arrive after mount, so this
  // scans every ready pane-tree change; pending/attempted request-key sets
  // dedupe actual fetches while still catching late restored tabs.
  useEffect(() => {
    if (!isWorkspaceLayoutReady) {
      return;
    }

    const restores = collectRestoredGitDiffDocumentContentRefreshes(
      workspace,
      pendingGitDiffDocumentContentRestoreKeysRef.current,
      attemptedGitDiffDocumentContentRestoreKeysRef.current,
    );
    if (restores.length === 0) {
      return;
    }

    for (const restore of restores) {
      pendingGitDiffDocumentContentRestoreKeysRef.current.add(
        restore.requestKey,
      );
      attemptedGitDiffDocumentContentRestoreKeysRef.current.add(
        restore.requestKey,
      );
      const currentVersion =
        (gitDiffPreviewRefreshVersionsRef.current.get(restore.requestKey) ??
          0) + 1;
      gitDiffPreviewRefreshVersionsRef.current.set(
        restore.requestKey,
        currentVersion,
      );

      setWorkspace((current) =>
        applyControlPanelLayout(
          updateGitDiffPreviewTabInWorkspaceState(
            current,
            restore.requestKey,
            (tab) => ({
              ...tab,
              isLoading: true,
              loadError: null,
            }),
          ),
        ),
      );

      void fetchGitDiff(restore.request)
        .then((diffPreview) => {
          pendingGitDiffDocumentContentRestoreKeysRef.current.delete(
            restore.requestKey,
          );
          if (
            !isMountedRef.current ||
            gitDiffPreviewRefreshVersionsRef.current.get(restore.requestKey) !==
              currentVersion
          ) {
            return;
          }
          appTestHooks?.onRestoredGitDiffDocumentContentUpdate?.("success");
          setWorkspace((current) =>
            applyControlPanelLayout(
              updateGitDiffPreviewTabInWorkspaceState(
                current,
                restore.requestKey,
                (tab) => ({
                  ...tab,
                  changeType: diffPreview.changeType,
                  changeSetId: diffPreview.changeSetId ?? null,
                  diff: diffPreview.diff,
                  documentEnrichmentNote:
                    diffPreview.documentEnrichmentNote ?? null,
                  documentContent: diffPreview.documentContent ?? null,
                  displayPath:
                    diffPreview.filePath ??
                    tab.displayPath ??
                    restore.request.path,
                  filePath:
                    diffPreview.language === "git-submodule"
                      ? null
                      : (diffPreview.filePath ?? null),
                  gitSectionId: restore.sectionId,
                  language: diffPreview.language ?? null,
                  summary: diffPreview.summary,
                  isLoading: false,
                  loadError: null,
                }),
              ),
            ),
          );
        })
        .catch((error) => {
          pendingGitDiffDocumentContentRestoreKeysRef.current.delete(
            restore.requestKey,
          );
          if (
            !isMountedRef.current ||
            gitDiffPreviewRefreshVersionsRef.current.get(restore.requestKey) !==
              currentVersion
          ) {
            return;
          }
          // Leave the tab visible but note the failure so the user can
          // reopen it manually. We deliberately do not close the tab: the
          // persisted stub still has a valid filePath + diff for raw
          // inspection.
          const errorMessage = getErrorMessage(error);
          appTestHooks?.onRestoredGitDiffDocumentContentUpdate?.("error");
          setWorkspace((current) =>
            applyControlPanelLayout(
              updateGitDiffPreviewTabInWorkspaceState(
                current,
                restore.requestKey,
                (tab) => ({
                  ...tab,
                  isLoading: false,
                  loadError: errorMessage,
                }),
              ),
            ),
          );
        });
    }
  }, [isWorkspaceLayoutReady, workspace.panes, workspaceViewId]);

  useEffect(() => {
    if (!workspaceFilesChangedEvent) {
      return;
    }

    const refreshes = collectGitDiffPreviewRefreshes(
      workspaceRef.current,
      workspaceFilesChangedEvent,
    );
    if (refreshes.length === 0) {
      return;
    }

    for (const refresh of refreshes) {
      const currentVersion =
        (gitDiffPreviewRefreshVersionsRef.current.get(refresh.requestKey) ??
          0) + 1;
      gitDiffPreviewRefreshVersionsRef.current.set(
        refresh.requestKey,
        currentVersion,
      );

      void fetchGitDiff(refresh.request)
        .then((diffPreview) => {
          if (
            gitDiffPreviewRefreshVersionsRef.current.get(refresh.requestKey) !==
            currentVersion
          ) {
            return;
          }

          setWorkspace((current) =>
            applyControlPanelLayout(
              updateGitDiffPreviewTabInWorkspaceState(
                current,
                refresh.requestKey,
                (tab) => ({
                  ...tab,
                  changeType: diffPreview.changeType,
                  changeSetId: diffPreview.changeSetId ?? null,
                  diff: diffPreview.diff,
                  documentEnrichmentNote:
                    diffPreview.documentEnrichmentNote ?? null,
                  documentContent: diffPreview.documentContent ?? null,
                  displayPath:
                    diffPreview.filePath ??
                    tab.displayPath ??
                    refresh.request.path,
                  filePath:
                    diffPreview.language === "git-submodule"
                      ? null
                      : (diffPreview.filePath ?? null),
                  gitSectionId: refresh.sectionId,
                  language: diffPreview.language ?? null,
                  summary: diffPreview.summary,
                  isLoading: false,
                  loadError: null,
                }),
              ),
            ),
          );
        })
        .catch((error) => {
          if (
            gitDiffPreviewRefreshVersionsRef.current.get(refresh.requestKey) !==
            currentVersion
          ) {
            return;
          }

          const errorMessage = getErrorMessage(error);
          setWorkspace((current) =>
            applyControlPanelLayout(
              updateGitDiffPreviewTabInWorkspaceState(
                current,
                refresh.requestKey,
                (tab) => ({
                  ...tab,
                  diff: "",
                  documentEnrichmentNote: null,
                  documentContent: null,
                  summary: `Failed to refresh ${refresh.sectionId} changes in ${refresh.request.path}`,
                  isLoading: false,
                  loadError: errorMessage,
                }),
              ),
            ),
          );
        });
    }
  }, [workspaceFilesChangedEvent]);

  useEffect(() => {
    isMountedRef.current = true;
    return () => {
      isMountedRef.current = false;
      activePromptPollCancelRef.current?.();
      activePromptPollCancelRef.current = null;
      activePromptPollSessionIdRef.current = null;
    };
  }, []);

  useEffect(() => {
    return () => {
      releaseDraftAttachments(
        Object.values(draftAttachmentsRef.current).flat(),
      );
    };
  }, []);

  useEffect(() => {
    function handleKeyDown(event: KeyboardEvent) {
      const key = event.key.toLowerCase();
      const hasPrimaryModifier = event.metaKey || event.ctrlKey;
      if (
        event.defaultPrevented ||
        key !== "f" ||
        !hasPrimaryModifier ||
        !event.shiftKey ||
        event.altKey ||
        isSettingsOpen ||
        pendingKillSessionId
      ) {
        return;
      }

      event.preventDefault();
      focusSessionListSearch(true);
    }

    window.addEventListener("keydown", handleKeyDown);
    return () => {
      window.removeEventListener("keydown", handleKeyDown);
    };
  }, [isSettingsOpen, pendingKillSessionId]);

  function renderWorkspaceControlSurface(
    paneId: string,
    fixedSection: ControlPanelSectionId | null = null,
  ): JSX.Element {
    return (
      <AppControlSurface
        paneId={paneId}
        fixedSection={fixedSection}
        controlPanelSurfaceRef={controlPanelSurfaceRef}
        collapsedSessionOrchestratorIdsBySurfaceId={
          collapsedSessionOrchestratorIdsBySurfaceId
        }
        paneLookup={paneLookup}
        sessionLookup={sessionLookup}
        workspace={workspace}
        standaloneControlSurfaceViewStateByTabId={
          standaloneControlSurfaceViewStateByTabId
        }
        projectLookup={projectLookup}
        selectedProjectId={selectedProjectId}
        activeSession={activeSession}
        sessions={sessions}
        orchestrators={orchestrators}
        openSessionIds={openSessionIds}
        sessionListFilter={sessionListFilter}
        setSessionListFilter={setSessionListFilter}
        sessionListHost={sessionListHost}
        setSessionListHost={setSessionListHost}
        sessionListSearchQuery={sessionListSearchQuery}
        setSessionListSearchQuery={setSessionListSearchQuery}
        sessionFilterCounts={sessionFilterCounts}
        sessionWorkingBreakdown={sessionWorkingBreakdown}
        testRunsByOwner={testRunsByOwner}
        hasSessionListSearch={hasSessionListSearch}
        sessionListSearchResults={sessionListSearchResults}
        filteredSessions={filteredSessions}
        controlPanelFilesystemRoot={controlPanelFilesystemRoot}
        controlPanelGitWorkdir={controlPanelGitWorkdir}
        controlPanelGitStatusCount={controlPanelGitStatusCount}
        setControlPanelGitStatusCount={setControlPanelGitStatusCount}
        workspaceFilesChangedEvent={workspaceFilesChangedEvent}
        projects={projects}
        projectSessionCounts={projectSessionCounts}
        remoteLookup={remoteLookup}
        projectScopedSessions={projectScopedSessions}
        isSettingsOpen={isSettingsOpen}
        setIsSettingsOpen={setIsSettingsOpen}
        isCreateSessionOpen={isCreateSessionOpen}
        isCreating={isCreating}
        isCreatingProject={isCreatingProject}
        controlPanelProjectOptions={controlPanelProjectOptions}
        controlPanelInlineIssueDetail={controlPanelInlineIssueDetail}
        backendConnectionState={backendConnectionState}
        workspaceViewId={workspaceViewId}
        deletingWorkspaceIds={deletingWorkspaceIds}
        workspacesListError={workspacesListError}
        isWorkspacesListLoading={isWorkspacesListLoading}
        workspaceSummaries={workspaceSummaries}
        windowId={windowId}
        pendingOrchestratorActionById={pendingOrchestratorActionById}
        killingSessionIds={killingSessionIds}
        pendingKillSessionId={pendingKillSessionId}
        killRevealSessionId={killRevealSessionId}
        sessionListSearchInputRef={sessionListSearchInputRef}
        setKillRevealSessionId={setKillRevealSessionId}
        setControlPanelFilesystemRoot={setControlPanelFilesystemRoot}
        setControlPanelGitWorkdir={setControlPanelGitWorkdir}
        setStandaloneControlSurfaceViewStateByTabId={
          setStandaloneControlSurfaceViewStateByTabId
        }
        setCollapsedSessionOrchestratorIdsBySurfaceId={
          setCollapsedSessionOrchestratorIdsBySurfaceId
        }
        setSelectedProjectId={setSelectedProjectId}
        setWorkspace={setWorkspace}
        handleSidebarSessionClick={handleSidebarSessionClick}
        handleKillSession={handleKillSession}
        handleSessionRenameRequest={handleSessionRenameRequest}
        handleControlPanelLauncherDragStart={
          handleControlPanelLauncherDragStart
        }
        handleControlPanelLauncherDragEnd={handleControlPanelLauncherDragEnd}
        handleOpenFilesystemTab={handleOpenFilesystemTab}
        handleOpenGitStatusTab={handleOpenGitStatusTab}
        handleOpenGitStatusDiffPreviewTab={handleOpenGitStatusDiffPreviewTab}
        handleOpenProjectListTab={handleOpenProjectListTab}
        handleOpenOrchestratorListTab={handleOpenOrchestratorListTab}
        handleOpenOrchestratorCanvasTab={handleOpenOrchestratorCanvasTab}
        handleOpenSessionListTab={handleOpenSessionListTab}
        handleOpenCanvasTab={handleOpenCanvasTab}
        handleOpenResponseBoardTab={handleOpenResponseBoardTab}
        handleOpenWorkTab={handleOpenWorkTab}
        openCreateProjectDialog={openCreateProjectDialog}
        openCreateSessionDialog={openCreateSessionDialog}
        handleOpenSourceTab={handleOpenSourceTab}
        handleOrchestratorStateUpdated={handleOrchestratorStateUpdated}
        handleProjectMenuRemoveProject={handleProjectMenuRemoveProject}
        handleProjectMenuStartSession={handleProjectMenuStartSession}
        handleOrchestratorRuntimeAction={handleOrchestratorRuntimeAction}
        handleDeleteWorkspace={handleDeleteWorkspace}
        workspaceRenameEditor={workspaceRenameEditor}
        handleOpenNewWorkspaceHere={handleOpenNewWorkspaceHere}
        handleOpenNewWorkspaceWindow={handleOpenNewWorkspaceWindow}
        handleOpenWorkspaceHere={handleOpenWorkspaceHere}
        refreshWorkspaceSummaries={refreshWorkspaceSummaries}
        handleRetryBackendConnection={handleRetryBackendConnection}
      />
    );
  }

  function renderControlPanelPaneBarActions(): JSX.Element {
    return (
      <>
        <ThemeModeToggle
          effectiveThemeKind={effectiveThemeKind}
          hasAutoOverride={
            themeMode === "auto" && themeSessionOverride !== null
          }
          onToggle={toggleThemeKind}
        />
      </>
    );
  }

  function renderControlPanelPaneBarStatus(): JSX.Element | null {
    return (
      <ControlPanelConnectionIndicator
        state={backendConnectionState}
        issueDetail={controlPanelInlineIssueDetail}
        onRetry={
          backendConnectionState === "connecting" ||
          backendConnectionState === "reconnecting" || backendConnectionState === "output-limited"
            ? handleRetryBackendConnection
            : undefined
        }
      />
    );
  }

  return (
    <SessionWaitsContext.Provider value={sessionWaits}>
    <TestRunsProvider runs={testRuns} overview={testRunOverview} activity={testRunActivities} viewRevision={testRunViewRevision}
      waits={testRunWaits} failures={testRunWaitFailures}
      dismissFailure={dismissTestRunWaitFailure} snapshotReady={hasAdoptedStateSnapshot} open={(sessionId = null, target, allProjects = false) => {
      setWorkspace(current => applyControlPanelLayout(openTestRunsInWorkspaceState(
        current, current.activePaneId, sessionId ?? activeSession?.id ?? null,
        allProjects || sessionId || target ? null : activeSession?.projectId ?? null, sessionId, target,
      )));
    }}>
    <div className="shell">
      <div className="background-orbit background-orbit-left" />
      <div className="background-orbit background-orbit-right" />

      <main className="workspace-shell">
        {remoteTransportStatuses.filter(status => status.code === "output_limit_exceeded").map(status => (
          <article className="thread-notice workspace-notice" role="status" key={status.remoteId}>
            {remoteConfigs.find(remote => remote.id === status.remoteId)?.name ?? status.remoteId}: live updates stopped because the output exceeded its limit. Displayed data may be stale. Disable and re-enable this remote in Settings to retry.
          </article>
        ))}
        {workspaceLayoutStorageError ? (
          <article className="thread-notice workspace-notice" role="alert">
            <div className="card-label">Workspace save paused</div>
            <p>{workspaceLayoutStorageError}</p>
            <button type="button" disabled={isWorkspaceLayoutRetrying} onClick={retryWorkspaceLayoutStorage}>
              {isWorkspaceLayoutRetrying ? "Retrying workspace save…" : "Retry workspace save"}
            </button>
          </article>
        ) : null}
        {requestError && !requestErrorShownInline ? (
          <article className="thread-notice workspace-notice">
            <div className="card-label">Backend</div>
            <p>{requestError}</p>
          </article>
        ) : null}

        <section
          className={`workspace-stage${
            workspaceHasOnlyControlPanel
              ? ` workspace-stage-control-panel-only workspace-stage-control-panel-only-${controlPanelSide}`
              : ""
          }`}
        >
          {workspace.root ? (
            <WorkspaceNodeView
              node={workspace.root}
              codexState={codexState}
              projectLookup={projectLookup}
              remoteLookup={remoteLookup}
              delegationWaits={delegationWaits}
              paneLookup={paneLookup}
              sessionLookup={sessionLookup}
              activePaneId={workspace.activePaneId}
              isLoading={isLoading}
              sendingSessionIds={sendingSessionIds}
              stoppingSessionIds={stoppingSessionIds}
              killingSessionIds={killingSessionIds}
              updatingSessionIds={updatingSessionIds}
              refreshingSessionModelOptionIds={refreshingSessionModelOptionIds}
              sessionModelOptionErrors={sessionModelOptionErrors}
              agentCommandsBySessionId={agentCommandsBySessionId}
              refreshingAgentCommandSessionIds={
                refreshingAgentCommandSessionIds
              }
              agentCommandErrors={agentCommandErrors}
              sessionSettingNotices={sessionSettingNotices}
              paneShouldStickToBottomRef={paneShouldStickToBottomRef}
              paneScrollPositionsRef={paneScrollPositionsRef}
              paneContentSignaturesRef={paneContentSignaturesRef}
              paneMessageContentSignaturesRef={
                paneMessageContentSignaturesRef
              }
              pendingScrollToBottomRequest={pendingScrollToBottomRequest}
              windowId={windowId}
              draggedTab={activeDraggedTab}
              getKnownDraggedTab={getKnownWorkspaceTabDrag}
              editorAppearance={editorAppearance}
              editorFontSizePx={editorFontSizePx}
              onActivatePane={handlePaneActivate}
              onSelectTab={handlePaneTabSelect}
              onCloseTab={handleCloseTab}
              onSplitPane={handleSplitPane}
              onResizeStart={handleSplitResizeStart}
              onTabDragStart={handleTabDragStart}
              onTabDragEnd={handleTabDragEnd}
              onTabDrop={handleTabDrop}
              onPaneViewModeChange={handlePaneViewModeChange}
              onOpenSourceTab={handleOpenSourceTab}
              onOpenMailboxTab={handleOpenMailboxTab}
              onOpenResponseBoardTab={handleOpenResponseBoardTab}
              onSetResponseBoardWorkspaceState={
                handleSetResponseBoardWorkspaceState
              }
              onOpenDiffPreviewTab={handleOpenDiffPreviewTab}
              onOpenGitStatusDiffPreviewTab={handleOpenGitStatusDiffPreviewTab}
              onOpenFilesystemTab={handleOpenFilesystemTab}
              onOpenGitStatusTab={handleOpenGitStatusTab}
              onOpenTerminalTab={handleOpenTerminalTab}
              onOpenInstructionDebuggerTab={handleOpenInstructionDebuggerTab}
              onOpenCanvasTab={handleOpenCanvasTab}
              onUpsertCanvasSessionCard={handleUpsertCanvasSessionCard}
              onRemoveCanvasSessionCard={handleRemoveCanvasSessionCard}
              onSetCanvasZoom={handleSetCanvasZoom}
              onPaneSourcePathChange={handlePaneSourcePathChange}
              onOpenConversationFromDiff={handleOpenConversationFromDiff}
              onInsertReviewIntoPrompt={handleInsertReviewIntoPrompt}
              onDraftCommit={handleDraftChange}
              onDraftAttachmentsAdd={handleDraftAttachmentsAdd}
              onDraftAttachmentRemove={handleDraftAttachmentRemove}
              onComposerError={setRequestError}
              onSend={handleSend}
              onCancelQueuedPrompt={handleCancelQueuedPrompt}
              onResumeSessionQueue={handleResumeSessionQueue}
              onApprovalDecision={handleApprovalDecision}
              onUserInputSubmit={handleUserInputSubmit}
              onMcpElicitationSubmit={handleMcpElicitationSubmit}
              onCodexAppRequestSubmit={handleCodexAppRequestSubmit}
              onStopSession={handleStopSession}
              onKillSession={handleKillSession}
              onRenameSessionRequest={handleSessionRenameRequest}
              onScrollToBottomRequestHandled={
                handleScrollToBottomRequestHandled
              }
              onSessionSettingsChange={handleSessionSettingsChange}
              onArchiveCodexThread={handleArchiveCodexThread}
              onCompactCodexThread={handleCompactCodexThread}
              onForkCodexThread={handleForkCodexThread}
              onRefreshSessionModelOptions={handleRefreshSessionModelOptions}
              pendingEngramMcpRevocationSessionIds={
                pendingEngramMcpRevocationSessionIds
              }
              onRefreshAgentCommands={handleRefreshAgentCommands}
              onCreateConversationMarker={handleCreateConversationMarker}
              onDeleteConversationMarker={handleDeleteConversationMarker}
              onRollbackCodexThread={handleRollbackCodexThread}
              onUnarchiveCodexThread={handleUnarchiveCodexThread}
              onOrchestratorStateUpdated={handleOrchestratorStateUpdated}
              renderControlPanel={renderWorkspaceControlSurface}
              renderControlPanelPaneBarStatus={renderControlPanelPaneBarStatus}
              renderControlPanelPaneBarActions={
                renderControlPanelPaneBarActions
              }
              workspaceFilesChangedEvent={workspaceFilesChangedEvent}
              backendConnectionState={backendConnectionState}
            />
          ) : (
            <div className="workspace-empty panel">
              <EmptyState
                title={
                  isLoading
                    ? "Connecting to backend"
                    : "No sessions in the workspace"
                }
                body={
                  isLoading
                    ? "Fetching session state from the Rust backend."
                    : "Select a session from the left rail or create a new one to start tiling."
                }
              />
            </div>
          )}
        </section>
      </main>
      <AppDialogs
        pendingKillSession={pendingKillSession}
        pendingKillPopoverRef={pendingKillPopoverRef}
        pendingKillPopoverStyle={pendingKillPopoverStyle}
        pendingKillConfirmButtonRef={pendingKillConfirmButtonRef}
        schedulePendingKillConfirmationClose={
          schedulePendingKillConfirmationClose
        }
        clearPendingKillCloseTimeout={clearPendingKillCloseTimeout}
        closePendingKillConfirmation={closePendingKillConfirmation}
        confirmKillSession={confirmKillSession}
        pendingSessionRenameSession={pendingSessionRenameSession}
        pendingSessionRenamePopoverRef={pendingSessionRenamePopoverRef}
        pendingSessionRenameStyle={pendingSessionRenameStyle}
        pendingSessionRenameInputRef={pendingSessionRenameInputRef}
        pendingSessionRenameDraft={pendingSessionRenameDraft}
        pendingSessionRoleDraft={pendingSessionRoleDraft}
        pendingSessionRenameValue={pendingSessionRenameValue}
        isPendingSessionRenameCreating={isPendingSessionRenameCreating}
        isPendingSessionRenameSubmitting={isPendingSessionRenameSubmitting}
        isPendingSessionRenameKilling={isPendingSessionRenameKilling}
        schedulePendingSessionRenameClose={schedulePendingSessionRenameClose}
        clearPendingSessionRenameCloseTimeout={
          clearPendingSessionRenameCloseTimeout
        }
        closePendingSessionRename={closePendingSessionRename}
        confirmSessionRename={confirmSessionRename}
        setPendingSessionRenameDraft={setPendingSessionRenameDraft}
        setPendingSessionRoleDraft={setPendingSessionRoleDraft}
        handlePendingSessionRenameNew={handlePendingSessionRenameNew}
        handlePendingSessionRenameKill={handlePendingSessionRenameKill}
        requestError={requestError}
        isCreateSessionOpen={isCreateSessionOpen}
        isCreating={isCreating}
        closeCreateSessionDialog={() => {
          setRequestError(null);
          setIsCreateSessionOpen(false);
        }}
        handleCreateSessionDialogSubmit={handleCreateSessionDialogSubmit}
        newSessionAgent={newSessionAgent}
        onChangeNewSessionAgent={setNewSessionAgent}
        defaultCodexReasoningEffort={defaultCodexReasoningEffort}
        defaultCodexModel={defaultCodexModel}
        handleDefaultCodexModelChange={handleDefaultCodexModelChange}
        handleDefaultCodexReasoningEffortChange={
          handleDefaultCodexReasoningEffortChange
        }
        defaultClaudeEffort={defaultClaudeEffort}
        defaultClaudeModel={defaultClaudeModel}
        handleDefaultClaudeModelChange={handleDefaultClaudeModelChange}
        handleDefaultClaudeEffortChange={handleDefaultClaudeEffortChange}
        defaultCursorModel={defaultCursorModel}
        handleDefaultCursorModelChange={handleDefaultCursorModelChange}
        defaultCursorMode={defaultCursorMode}
        onChangeDefaultCursorMode={setDefaultCursorMode}
        defaultGeminiModel={defaultGeminiModel}
        defaultGeminiEffort={defaultGeminiEffort}
        handleDefaultGeminiEffortChange={handleDefaultGeminiEffortChange}
        defaultKimiModel={defaultKimiModel}
        defaultKimiApprovalMode={defaultKimiApprovalMode}
        handleDefaultKimiApprovalModeChange={handleDefaultKimiApprovalModeChange}
        defaultKimiEffort={defaultKimiEffort}
        handleDefaultKimiEffortChange={handleDefaultKimiEffortChange}
        handleDefaultGeminiModelChange={handleDefaultGeminiModelChange}
        handleDefaultKimiModelChange={handleDefaultKimiModelChange}
        defaultGeminiApprovalMode={defaultGeminiApprovalMode}
        onChangeDefaultGeminiApprovalMode={handleDefaultGeminiApprovalModeChange}
        defaultOpenCodeModel={defaultOpenCodeModel}
        defaultOpenCodeApprovalMode={defaultOpenCodeApprovalMode}
        handleDefaultOpenCodeApprovalModeChange={handleDefaultOpenCodeApprovalModeChange}
        handleDefaultOpenCodeModelChange={handleDefaultOpenCodeModelChange}
        createSessionProjectId={createSessionProjectId}
        createSessionProjectOptions={createSessionProjectOptions}
        onChangeCreateSessionProjectId={setCreateSessionProjectId}
        createSessionProjectHint={createSessionProjectHint}
        createSessionProjectSelectionError={createSessionProjectSelectionError}
        createSessionAgentReadiness={createSessionAgentReadiness}
        createSessionBlocked={createSessionBlocked}
        isCreateProjectOpen={isCreateProjectOpen}
        isCreatingProject={isCreatingProject}
        closeCreateProjectDialog={() => {
          setRequestError(null);
          setIsCreateProjectOpen(false);
        }}
        handleCreateProject={handleCreateProject}
        newProjectRemoteId={newProjectRemoteId}
        createProjectRemoteOptions={createProjectRemoteOptions}
        onChangeNewProjectRemoteId={setNewProjectRemoteId}
        newProjectSelectedRemote={newProjectSelectedRemote}
        newProjectUsesLocalRemote={newProjectUsesLocalRemote}
        newProjectRootPath={newProjectRootPath}
        onChangeNewProjectRootPath={setNewProjectRootPath}
        handlePickProjectRoot={handlePickProjectRoot}
        isSettingsOpen={isSettingsOpen}
        closeSettingsDialog={() => setIsSettingsOpen(false)}
        settingsTab={settingsTab}
        setSettingsTab={setSettingsTab}
        activeStyle={activeStyle}
        activeTheme={activeTheme}
        activeThemeKind={effectiveThemeKind}
        lightThemeId={lightThemeId}
        darkThemeId={darkThemeId}
        themeMode={themeMode}
        themeSessionOverride={themeSessionOverride}
        styleId={styleId}
        returnToAuto={returnToAuto}
        setThemeMode={setThemeMode}
        setStyleId={setStyleId}
        setThemeId={setThemeId}
        activeMarkdownTheme={activeMarkdownTheme}
        activeMarkdownStyle={activeMarkdownStyle}
        markdownThemeId={markdownThemeId}
        markdownStyleId={markdownStyleId}
        diagramThemeOverrideMode={diagramThemeOverrideMode}
        diagramLook={diagramLook}
        diagramPalette={diagramPalette}
        setMarkdownThemeId={setMarkdownThemeId}
        setMarkdownStyleId={setMarkdownStyleId}
        setDiagramThemeOverrideMode={setDiagramThemeOverrideMode}
        setDiagramLook={setDiagramLook}
        setDiagramPalette={setDiagramPalette}
        densityPercent={densityPercent}
        editorFontSizePx={editorFontSizePx}
        fontSizePx={fontSizePx}
        setDensityPercent={setDensityPercent}
        setEditorFontSizePx={setEditorFontSizePx}
        setFontSizePx={setFontSizePx}
        remoteConfigs={remoteConfigs}
        onSaveRemotes={(nextRemotes) => {
          void persistAppPreferences({ remotes: nextRemotes });
        }}
        telegramConfig={telegramConfig}
        engramHostSettings={engramHostSettings}
        projects={projects}
        sessions={sessions}
        handleOrchestratorStateUpdated={handleOrchestratorStateUpdated}
        defaultCodexApprovalPolicy={defaultCodexApprovalPolicy}
        defaultCodexSandboxMode={defaultCodexSandboxMode}
        setDefaultCodexApprovalPolicy={handleDefaultCodexApprovalPolicyChange}
        setDefaultCodexSandboxMode={handleDefaultCodexSandboxModeChange}
        defaultClaudeApprovalMode={defaultClaudeApprovalMode}
        setDefaultClaudeApprovalMode={handleDefaultClaudeApprovalModeChange}
      />
    </div>
    </TestRunsProvider>
    </SessionWaitsContext.Provider>
  );
}
