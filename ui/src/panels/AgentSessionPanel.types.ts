// Owns: public prop and handler types for AgentSessionPanel surfaces.
// Does not own: session rendering, composer behavior, or virtualization logic.
// Split from: ui/src/panels/AgentSessionPanel.tsx.

import type {
  ClipboardEvent as ReactClipboardEvent,
  JSX,
  ReactNode,
  RefObject,
} from "react";
import type {
  ApprovalDecision,
  AgentCommand,
  ApprovalPolicy,
  ClaudeApprovalMode,
  ClaudeEffortLevel,
  CodexReasoningEffort,
  CommandMessage,
  ConversationMarker,
  CreateConversationMarkerOptions,
  CursorMode,
  DiffMessage,
  GeminiApprovalMode,
  ImageAttachment,
  JsonValue,
  Message,
  McpElicitationAction,
  PendingPrompt,
  SandboxMode,
  Session,
  SessionModelOptionsRefreshRequest,
} from "../types";
import type { PaneViewMode } from "../workspace-types";
import type {
  CodexAppRequestSubmitHandler,
  McpElicitationSubmitHandler,
  RenderMessageCard,
  UserInputSubmitHandler,
  VirtualizedConversationMessageListHandle,
  VirtualizedConversationMessageListHandleRef,
} from "./virtualized-conversation-types";
import type { SpawnDelegationOptions } from "./agent-session-panel-helpers";

export type DraftImageAttachment = ImageAttachment & {
  base64Data: string;
  id: string;
  previewUrl: string;
};

export type PromptHistoryState = {
  index: number;
  draft: string;
};

export type AgentCommandResolverErrorState = {
  message: string;
  sessionId: string;
};

export type CreateConversationMarkerHandlerResult =
  | boolean
  | void
  | Promise<boolean | void>;

export type SessionSettingsField =
  | "kimiApprovalMode"
  | "kimiMode"
  | "opencodeApprovalMode"
  | "model"
  | "sandboxMode"
  | "approvalPolicy"
  | "reasoningEffort"
  | "codexFastMode"
  | "claudeApprovalMode"
  | "claudeEffort"
  | "cursorMode"
  | "geminiApprovalMode"
  | "geminiEffort"
  | "opencodeEffort"
  | "kimiEffort"
  | "opencodeMode";

export type SessionSettingsValue =
  | string
  | SandboxMode
  | ApprovalPolicy
  | ClaudeEffortLevel
  | CodexReasoningEffort
  | ClaudeApprovalMode
  | CursorMode
  | GeminiApprovalMode;

export type SpawnDelegationHandler = (
  sessionId: string,
  prompt: string,
  options?: SpawnDelegationOptions,
) => Promise<boolean>;

export type AgentSessionPanelProps = {
  paneId: string;
  viewMode: PaneViewMode;
  activeSessionId: string | null;
  liveTailPinned?: boolean;
  onOverviewNavigateStart?: () => void;
  scrollStateKey?: string;
  isLoading: boolean;
  isUpdating: boolean;
  commandMessages: CommandMessage[];
  diffMessages: DiffMessage[];
  scrollContainerRef: RefObject<HTMLElement | null>;
  virtualizerHandleRef?: VirtualizedConversationMessageListHandleRef;
  onApprovalDecision: (
    sessionId: string,
    messageId: string,
    decision: ApprovalDecision,
  ) => void;
  onUserInputSubmit: UserInputSubmitHandler;
  onMcpElicitationSubmit: McpElicitationSubmitHandler;
  onCodexAppRequestSubmit: CodexAppRequestSubmitHandler;
  onCancelQueuedPrompt: (sessionId: string, promptId: string) => void;
  /** Releases the queue a Stop left paused; optional so presentational
   * harnesses without the action still type-check. */
  onResumeSessionQueue?: (sessionId: string) => void;
  onCreateConversationMarker?: (
    sessionId: string,
    messageId: string,
    options?: CreateConversationMarkerOptions,
  ) => CreateConversationMarkerHandlerResult;
  onDeleteConversationMarker?: (sessionId: string, markerId: string) => void;
  onPinResponseBoardMessage?: (sessionId: string, messageId: string) => void;
  onOpenMailbox?: (mailboxId: string) => void;
  onSessionSettingsChange: (
    sessionId: string,
    field: SessionSettingsField,
    value: SessionSettingsValue,
  ) => void;
  conversationSearchQuery: string;
  conversationSearchMatchedItemKeys: ReadonlySet<string>;
  conversationSearchActiveItemKey: string | null;
  onConversationSearchItemMount: (
    itemKey: string,
    node: HTMLElement | null,
  ) => void;
  renderCommandCard: (message: CommandMessage) => JSX.Element | null;
  renderDiffCard: (message: DiffMessage) => JSX.Element | null;
  renderMessageCard: RenderMessageCard;
  renderPromptSettings: (
    paneId: string,
    session: Session,
    isUpdating: boolean,
    onSessionSettingsChange: (
      sessionId: string,
      field: SessionSettingsField,
      value: SessionSettingsValue,
    ) => void,
  ) => JSX.Element | null;
};

export type SessionBodyProps = {
  paneId: string;
  viewMode: PaneViewMode;
  scrollContainerRef: RefObject<HTMLElement | null>;
  virtualizerHandleRef?: VirtualizedConversationMessageListHandleRef;
  activeSessionId: string | null;
  liveTailPinned: boolean;
  onOverviewNavigateStart?: () => void;
  scrollStateKey: string;
  isLoading: boolean;
  isUpdating: boolean;
  commandMessages: CommandMessage[];
  diffMessages: DiffMessage[];
  onApprovalDecision: (
    sessionId: string,
    messageId: string,
    decision: ApprovalDecision,
  ) => void;
  onUserInputSubmit: UserInputSubmitHandler;
  pendingUserInputMessageIds: ReadonlySet<string>;
  onMcpElicitationSubmit: McpElicitationSubmitHandler;
  onCodexAppRequestSubmit: CodexAppRequestSubmitHandler;
  onCancelQueuedPrompt: (sessionId: string, promptId: string) => void;
  /** Releases the queue a Stop left paused; optional so presentational
   * harnesses without the action still type-check. */
  onResumeSessionQueue?: (sessionId: string) => void;
  onCreateConversationMarker: (
    sessionId: string,
    messageId: string,
    options?: CreateConversationMarkerOptions,
  ) => CreateConversationMarkerHandlerResult;
  onDeleteConversationMarker: (sessionId: string, markerId: string) => void;
  onPinResponseBoardMessage: (sessionId: string, messageId: string) => void;
  onOpenMailbox: (mailboxId: string) => void;
  onSessionSettingsChange: (
    sessionId: string,
    field: SessionSettingsField,
    value: SessionSettingsValue,
  ) => void;
  conversationSearchQuery: string;
  conversationSearchMatchedItemKeys: ReadonlySet<string>;
  conversationSearchActiveItemKey: string | null;
  onConversationSearchItemMount: (
    itemKey: string,
    node: HTMLElement | null,
  ) => void;
  renderCommandCard: (message: CommandMessage) => JSX.Element | null;
  renderDiffCard: (message: DiffMessage) => JSX.Element | null;
  renderMessageCard: RenderMessageCard;
  renderPromptSettings: (
    paneId: string,
    session: Session,
    isUpdating: boolean,
    onSessionSettingsChange: (
      sessionId: string,
      field: SessionSettingsField,
      value: SessionSettingsValue,
    ) => void,
  ) => JSX.Element | null;
};

export type AgentSessionPanelFooterProps = {
  queueStatus?: ReactNode;
  paneId: string;
  viewMode: PaneViewMode;
  isPaneActive: boolean;
  activeSessionId: string | null;
  formatByteSize: (byteSize: number) => string;
  isSending: boolean;
  isStopping: boolean;
  isSessionBusy: boolean;
  // Idle, but a pending delegation or test-run wait would resume it: Stop
  // stays offered so the operator can keep that work from resuming it.
  canStopWaitingSession?: boolean;
  isUpdating: boolean;
  showNewResponseIndicator: boolean;
  newResponseIndicatorLabel: string;
  newResponseIndicatorQueuedCount: number;
  footerModeLabel: string;
  onScrollToLatest: () => void;
  onDraftCommit: (sessionId: string, nextValue: string) => void;
  onDraftAttachmentRemove: (sessionId: string, attachmentId: string) => void;
  isRefreshingModelOptions: boolean;
  isEngramMcpRevocationPending?: boolean;
  modelOptionsError: string | null;
  agentCommands: AgentCommand[];
  hasLoadedAgentCommands: boolean;
  isRefreshingAgentCommands: boolean;
  agentCommandsError: string | null;
  onRefreshSessionModelOptions: SessionModelOptionsRefreshRequest;
  onRefreshAgentCommands: (sessionId: string) => void;
  onSend: (
    sessionId: string,
    draftText?: string,
    expandedText?: string | null,
  ) => boolean;
  canSpawnDelegation?: boolean;
  onSpawnDelegation?: SpawnDelegationHandler;
  onSessionSettingsChange: (
    sessionId: string,
    field: SessionSettingsField,
    value: SessionSettingsValue,
  ) => void;
  onStopSession: (sessionId: string) => void;
  onPaste: (event: ReactClipboardEvent<HTMLTextAreaElement>) => void;
};

export type SessionComposerProps = {
  paneId: string;
  isPaneActive: boolean;
  sessionId: string | null;
  formatByteSize: (byteSize: number) => string;
  isSending: boolean;
  isStopping: boolean;
  isSessionBusy: boolean;
  canStopWaitingSession?: boolean;
  isUpdating: boolean;
  isRefreshingModelOptions: boolean;
  isEngramMcpRevocationPending: boolean;
  modelOptionsError: string | null;
  agentCommands: AgentCommand[];
  hasLoadedAgentCommands: boolean;
  isRefreshingAgentCommands: boolean;
  agentCommandsError: string | null;
  showNewResponseIndicator: boolean;
  newResponseIndicatorLabel: string;
  newResponseIndicatorQueuedCount: number;
  onScrollToLatest: () => void;
  onDraftCommit: (sessionId: string, nextValue: string) => void;
  onDraftAttachmentRemove: (sessionId: string, attachmentId: string) => void;
  onRefreshSessionModelOptions: SessionModelOptionsRefreshRequest;
  onRefreshAgentCommands: (sessionId: string) => void;
  onSend: (
    sessionId: string,
    draftText?: string,
    expandedText?: string | null,
  ) => boolean;
  canSpawnDelegation?: boolean;
  onSpawnDelegation?: SpawnDelegationHandler;
  onSessionSettingsChange: (
    sessionId: string,
    field: SessionSettingsField,
    value: SessionSettingsValue,
  ) => void;
  onStopSession: (sessionId: string) => void;
  onPaste: (event: ReactClipboardEvent<HTMLTextAreaElement>) => void;
};

export type SessionConversationPageProps = {
  renderMessageCard: RenderMessageCard;
  session: Session;
  liveTailPinned: boolean;
  onOverviewNavigateStart?: () => void;
  scrollStateKey: string;
  scrollContainerRef: RefObject<HTMLElement | null>;
  virtualizerHandleRef?: VirtualizedConversationMessageListHandleRef;
  isActive: boolean;
  isLoading: boolean;
  onApprovalDecision: (
    sessionId: string,
    messageId: string,
    decision: ApprovalDecision,
  ) => void;
  onUserInputSubmit: UserInputSubmitHandler;
  pendingUserInputMessageIds: ReadonlySet<string>;
  onMcpElicitationSubmit: McpElicitationSubmitHandler;
  onCodexAppRequestSubmit: CodexAppRequestSubmitHandler;
  onCancelQueuedPrompt: (sessionId: string, promptId: string) => void;
  /** Releases the queue a Stop left paused; optional so presentational
   * harnesses without the action still type-check. */
  onResumeSessionQueue?: (sessionId: string) => void;
  onCreateConversationMarker: (
    sessionId: string,
    messageId: string,
    options?: CreateConversationMarkerOptions,
  ) => CreateConversationMarkerHandlerResult;
  onDeleteConversationMarker: (sessionId: string, markerId: string) => void;
  onPinResponseBoardMessage: (sessionId: string, messageId: string) => void;
  onOpenMailbox: (mailboxId: string) => void;
  conversationSearchQuery: string;
  conversationSearchMatchedItemKeys: ReadonlySet<string>;
  conversationSearchActiveItemKey: string | null;
  onConversationSearchItemMount: (
    itemKey: string,
    node: HTMLElement | null,
  ) => void;
};

export type ConversationMessageListProps = {
  visiblePendingPrompts?: readonly PendingPrompt[];
  historyBeforePx?: number;
  historyAfterPx?: number;
  historyPrefixCorrectionPending?: boolean;
  renderMessageCard: RenderMessageCard;
  sessionId: string;
  messageStartIndex: number;
  messages: Message[];
  scrollContainerRef: RefObject<HTMLElement | null>;
  tailFollowIntent: boolean;
  virtualizerHandleRef?: {
    current: VirtualizedConversationMessageListHandle | null;
  };
  isActive: boolean;
  onApprovalDecision: (
    sessionId: string,
    messageId: string,
    decision: ApprovalDecision,
  ) => void;
  onUserInputSubmit: UserInputSubmitHandler;
  pendingUserInputMessageIds: ReadonlySet<string>;
  onMcpElicitationSubmit: McpElicitationSubmitHandler;
  onCodexAppRequestSubmit: CodexAppRequestSubmitHandler;
  conversationSearchQuery: string;
  conversationSearchMatchedItemKeys: ReadonlySet<string>;
  conversationSearchActiveItemKey: string | null;
  onConversationSearchItemMount: (
    itemKey: string,
    node: HTMLElement | null,
  ) => void;
  forceVirtualized?: boolean;
};
