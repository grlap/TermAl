// Owns public types for the virtualized conversation list.
// Does not own rendering, measurement, or scroll orchestration.
// Split from: ui/src/panels/VirtualizedConversationMessageList.tsx.
import type {
  ApprovalDecision,
  JsonValue,
  McpElicitationAction,
  Message,
} from "../types";
import type {
  VirtualizedRange,
  VisibleMessageAnchor,
} from "./virtualized-conversation-measurement";

export type UserInputSubmitHandler = (
  sessionId: string,
  messageId: string,
  answers: Record<string, string[]> | null,
) => Promise<void>;

export type BoundUserInputSubmitHandler = (
  messageId: string,
  answers: Record<string, string[]> | null,
) => Promise<void>;

export type McpElicitationSubmitHandler = (
  sessionId: string,
  messageId: string,
  action: McpElicitationAction,
  content?: JsonValue,
) => void;

export type BoundMcpElicitationSubmitHandler = (
  messageId: string,
  action: McpElicitationAction,
  content?: JsonValue,
) => void;

export type CodexAppRequestSubmitHandler = (
  sessionId: string,
  messageId: string,
  result: JsonValue,
) => void;

export type BoundCodexAppRequestSubmitHandler = (
  messageId: string,
  result: JsonValue,
) => void;

export type RenderMessageCard = (
  message: Message,
  preferImmediateHeavyRender: boolean,
  onApprovalDecision: (messageId: string, decision: ApprovalDecision) => void,
  onUserInputSubmit: BoundUserInputSubmitHandler,
  onMcpElicitationSubmit: BoundMcpElicitationSubmitHandler,
  onCodexAppRequestSubmit: BoundCodexAppRequestSubmitHandler,
  userInputSubmissionPending?: boolean,
) => JSX.Element | null;

export type VirtualizedConversationJumpOptions = {
  // `center` is the default. `flush` is for callers that need the target DOM
  // mounted before the next browser paint.
  align?: "start" | "center" | "end";
  flush?: boolean;
  // Detached viewport restoration must not let proximity to the physical
  // bottom silently transfer authority back to tail-follow.
  preserveDetachedAuthority?: boolean;
  // When present, message identity is restored at this exact viewport offset
  // instead of using a generic alignment.
  viewportOffsetPx?: number;
};

export type VirtualizedConversationLayoutMessage = {
  messageId: string;
  messageIndex: number;
  pageIndex: number;
  type: Message["type"];
  author: Message["author"];
  // Estimated document-space top; per-message geometry is not measured.
  estimatedTopPx: number;
  estimatedHeightPx: number;
  // Page-level measured height copied onto each message in the page; null until
  // that page has reported its real DOM height.
  measuredPageHeightPx: number | null;
};

export type VirtualizedConversationLayoutSnapshot = {
  // A point-in-time snapshot for overview/marker navigation. Identity changes
  // as layout and scroll state changes; it is not a subscription object.
  sessionId: string;
  messageCount: number;
  estimatedTotalHeightPx: number;
  /** Resident pages only, excluding estimated nonresident history space. */
  estimatedResidentHeightPx?: number;
  viewportTopPx: number;
  viewportHeightPx: number;
  viewportWidthPx: number;
  isActive: boolean;
  visiblePageRange: VirtualizedRange;
  mountedPageRange: VirtualizedRange;
  messages: VirtualizedConversationLayoutMessage[];
};

export type VirtualizedConversationViewportSnapshot = Omit<
  VirtualizedConversationLayoutSnapshot,
  "messages"
> & {
  // Identifies the loaded message window behind a viewport-only snapshot. This
  // prevents overview projections from reusing tail-window translations after
  // the virtualizer moves to a different same-size window.
  windowStartMessageId?: string | null;
  windowEndMessageId?: string | null;
};

export type ViewportAnchorRestoreOptions = {
  isCurrent: () => boolean;
  beforeRestore: () => void;
  onRestored: () => void;
};

export type DeferredViewportAnchor = VisibleMessageAnchor & {
  // The slot's measured position in scroll coordinates at a provisional
  // landing. A prepend can move the slot before native scroll delivery.
  measuredSlotTop?: number;
  isCurrent?: () => boolean;
  onRestored?: () => void;
};

export type VirtualizedConversationMessageListHandle = {
  // Stable for the lifetime of the mount. Methods read the latest layout
  // state internally, so consumers can keep the handle as an effect dependency
  // without retriggering on every virtualized layout update.
  getLayoutSnapshot: () => VirtualizedConversationLayoutSnapshot;
  getViewportSnapshot: () => VirtualizedConversationViewportSnapshot;
  // Imperative navigation is user-owned even when its eventual DOM write is
  // delayed by bounded history adoption. The generation token lets callers
  // cancel that delayed write if any newer wheel/key/thumb input takes over.
  // An origin lets the initiating navigation recognize its own DOM signal.
  beginUserScrollNavigation: (origin?: object) => number;
  // Layout work also expires on a position restore. Pending user commands
  // compare only the generation of the last navigation or reader movement.
  getUserScrollGeneration: (scope?: "navigation") => number;
  getUnreportedScroll?: () => VisibleMessageAnchor["unreportedScroll"];
  recordReaderPosition?: (
    top: number,
    anchor: VisibleMessageAnchor | null,
    landing: { moved: boolean; clampedSlotTop?: number },
  ) => void;
  retryClampedAnchor?: () => void;
  // A measured prepend or deferred anchor supersedes a pending prefix estimate.
  getPrependRestoreVersion?: () => number;
  // Returns false when the list is inactive, the scroll node is missing, or the
  // target cannot be resolved from the currently loaded transcript.
  jumpToMessageId: (
    messageId: string,
    options?: VirtualizedConversationJumpOptions,
  ) => boolean;
  jumpToMessageIndex: (
    messageIndex: number,
    options?: VirtualizedConversationJumpOptions,
  ) => boolean;
  // Restores reader-owned identity rather than an absolute pixel. The first
  // write mounts the anchor's page; a layout-phase correction then preserves
  // the message's exact viewport offset against fresh measurements.
  // True means accepted, not measured completion. Scoped callers retain their
  // original identity until onRestored confirms the actual mounted slot.
  restoreViewportAnchor: (
    anchor: VisibleMessageAnchor,
    options?: ViewportAnchorRestoreOptions,
  ) => boolean;
  // Publication happens after the child commits its map/geometry, including
  // deferred commits that do not rerender the parent pane.
  subscribeToCommittedLayout?: (listener: () => void) => () => void;
};

export type VirtualizedConversationMessageListHandleRef = {
  // Set while the list is mounted; cleared on unmount.
  current: VirtualizedConversationMessageListHandle | null;
  // A renderer switch or an append can precede native scroll.
  captureBeforeListUpdate?: (sessionId: string, mountingVirtualizer: boolean) => (() => void) | undefined;
  reconcileTailFollow?: (sessionId: string) => boolean;
  onListMount?: (sessionId: string) => void;
  // Pane commands and a drag release can supersede a jump before the
  // virtualizer observes any scroll. Check again before a delayed write.
  capturePaneNavigation?: (stage: "request" | "correction") => () => boolean;
  // Publish successful explicit jumps before their native scroll is delivered.
  // Omit the anchor after native centering so the pane remeasures the landing.
  onMessageJump?: (sessionId: string, anchor?: VisibleMessageAnchor | null, wasFollowing?: boolean) => void;
  // Ordinary lists center a mounted slot asynchronously with scrollIntoView.
  onBeforeMarkerScroll?: (sessionId: string, target: HTMLElement) => void;
  // A prompt below the history window has its own pane-owned offset.
  hasQueuedReader?: (sessionId: string) => boolean;
  // A numeric fallback can show a different row until the saved message arrives.
  getPendingRestoreMessageId?: () => string | undefined;
};

export type UserScrollKind = "incremental" | "page_jump" | "seek" | null;

export type MessageWindowSnapshot = {
  ids: string[];
  sessionId: string;
};
