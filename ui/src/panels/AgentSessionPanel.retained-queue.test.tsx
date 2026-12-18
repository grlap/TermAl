import {
  act,
  createEvent,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import {
  StrictMode,
  startTransition,
  useLayoutEffect,
  type ClipboardEvent as ReactClipboardEvent,
  type RefObject,
} from "react";
import { flushSync } from "react-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import * as slashPalette from "./session-slash-palette";
import {
  AgentSessionPanel,
  AgentSessionPanelFooter,
} from "./AgentSessionPanel";
import { splitAgentCommandResolverTail } from "./session-agent-command-submission";
import { VirtualizedConversationMessageList } from "./VirtualizedConversationMessageList";
import { SessionQueueStatus } from "./SessionQueueStatus";
import { SessionActivityStrip } from "./session-activity-cards";
import { notifyMessageStackScrollWrite } from "../message-stack-scroll-sync";
import { MessageCard } from "../message-cards";
import { applyDeltaToSessions } from "../live-updates";
import {
  resetSessionStoreForTesting,
  syncComposerSessionsStore,
  useSessionRecordSnapshot,
} from "../session-store";
import {
  DEFAULT_CONVERSATION_MARKER_COLOR,
  normalizeConversationMarkerColor,
} from "../conversation-marker-colors";
import {
  VIRTUALIZED_MESSAGE_GAP_PX,
  buildVirtualizedMessageLayout,
  clampVirtualizedViewportScrollTop,
  estimateConversationMessageHeight,
  getAdjustedVirtualizedScrollTopForHeightChange,
  getScrollContainerBottomGap,
  isScrollContainerAtPhysicalBottom,
  isScrollContainerNearBottom,
} from "./conversation-virtualization";
import type {
  CommandMessage,
  ConversationMarker,
  DeltaEvent,
  DiffMessage,
  Message,
  Session,
} from "../types";
import { RESPONSE_BOARD_MESSAGE_MIME } from "../response-board";

function extractCssBlock(source: string, headerPattern: RegExp) {
  const match = source.match(headerPattern);
  if (!match || match.index === undefined) {
    throw new Error(`Missing CSS block matching ${headerPattern}`);
  }

  const openingBrace = source.indexOf("{", match.index + match[0].length);
  if (openingBrace < 0) {
    throw new Error(`Missing opening brace for CSS block ${headerPattern}`);
  }

  let depth = 0;
  let quote: '"' | "'" | null = null;
  let inComment = false;
  for (let index = openingBrace; index < source.length; index += 1) {
    const character = source[index];
    const nextCharacter = source[index + 1];
    if (inComment) {
      if (character === "*" && nextCharacter === "/") {
        inComment = false;
        index += 1;
      }
      continue;
    }
    if (quote) {
      if (character === "\\") {
        index += 1;
      } else if (character === quote) {
        quote = null;
      }
      continue;
    }
    if (character === "/" && nextCharacter === "*") {
      inComment = true;
      index += 1;
    } else if (character === '"' || character === "'") {
      quote = character;
    } else if (character === "{") {
      depth += 1;
    } else if (character === "}") {
      depth -= 1;
      if (depth === 0) {
        return source.slice(openingBrace + 1, index);
      }
    }
  }

  throw new Error(`Missing closing brace for CSS block ${headerPattern}`);
}

function makeSession(id: string, overrides?: Partial<Session>): Session {
  return {
    id,
    name: id,
    emoji: "x",
    agent: "Codex",
    workdir: "/tmp",
    model: "test-model",
    status: "idle",
    preview: "",
    messages: [],
    ...overrides,
  };
}

function makeTextMessages(count: number): Message[] {
  return Array.from({ length: count }, (_, index) => ({
    id: `message-${index + 1}`,
    type: "text",
    timestamp: `10:${String(index).padStart(2, "0")}`,
    author: index % 2 === 0 ? "you" : "assistant",
    text: `Message ${index + 1}`,
  }));
}

function installLongTranscriptScrollNodeMocks(scrollNode: HTMLElement) {
  const originalGetBoundingClientRect = Element.prototype.getBoundingClientRect;
  let scrollTop = 20_000;
  let scrollHeight = 24_000;

  Object.defineProperty(scrollNode, "clientHeight", {
    configurable: true,
    get: () => 600,
  });
  Object.defineProperty(scrollNode, "clientWidth", {
    configurable: true,
    get: () => 1000,
  });
  Object.defineProperty(scrollNode, "scrollHeight", {
    configurable: true,
    get: () => scrollHeight,
  });
  Object.defineProperty(scrollNode, "scrollTop", {
    configurable: true,
    get: () => scrollTop,
    set: (nextValue: number) => {
      scrollTop = nextValue;
    },
  });

  Element.prototype.getBoundingClientRect =
    function getBoundingClientRectMock() {
      const element = this as HTMLElement;
      if (element === scrollNode) {
        return {
          bottom: 600,
          height: 600,
          left: 0,
          right: 1000,
          top: 0,
          width: 1000,
          x: 0,
          y: 0,
          toJSON: () => ({}),
        } as DOMRect;
      }
      if (element.classList.contains("virtualized-message-page")) {
        return {
          bottom: 600,
          height: 600,
          left: 0,
          right: 1000,
          top: 0,
          width: 1000,
          x: 0,
          y: 0,
          toJSON: () => ({}),
        } as DOMRect;
      }
      if (element.classList.contains("virtualized-message-slot")) {
        return {
          bottom: 80,
          height: 80,
          left: 0,
          right: 1000,
          top: 0,
          width: 1000,
          x: 0,
          y: 0,
          toJSON: () => ({}),
        } as DOMRect;
      }
      return originalGetBoundingClientRect.call(this);
    };

  return {
    cleanup() {
      Element.prototype.getBoundingClientRect = originalGetBoundingClientRect;
    },
    setScrollTop(nextValue: number) {
      scrollTop = nextValue;
    },
    setScrollHeight(nextValue: number) {
      scrollHeight = nextValue;
    },
  };
}

function makeCommandMessages(count: number): CommandMessage[] {
  return Array.from({ length: count }, (_, index) => ({
    id: `command-${index + 1}`,
    type: "command",
    timestamp: `10:${String(index).padStart(2, "0")}`,
    author: "assistant",
    command: "pwd",
    output: ".",
    status: "success",
  }));
}

function makeDiffMessages(count: number): DiffMessage[] {
  return Array.from({ length: count }, (_, index) => ({
    id: `diff-${index + 1}`,
    type: "diff",
    timestamp: `10:${String(index).padStart(2, "0")}`,
    author: "assistant",
    filePath: `file-${index + 1}.ts`,
    summary: `Changed file ${index + 1}`,
    diff: "@@ -1 +1 @@\n-old\n+new",
    changeType: "edit",
  }));
}

function makeConversationMarker(
  input: Partial<ConversationMarker> &
    Pick<ConversationMarker, "id" | "messageId" | "name">,
): ConversationMarker {
  const { id, messageId, name, ...overrides } = input;
  return {
    id,
    sessionId: "session-1",
    kind: "decision",
    name,
    body: null,
    color: "#22c55e",
    messageId,
    messageIndexHint: 0,
    endMessageId: null,
    endMessageIndexHint: null,
    createdAt: "2026-05-01 10:00:00",
    updatedAt: "2026-05-01 10:00:00",
    createdBy: "user",
    ...overrides,
  };
}

const EMPTY_AGENT_COMMANDS: {
  kind?: "promptTemplate" | "nativeSlash";
  name: string;
  description: string;
  content: string;
  source: string;
  argumentHint?: string | null;
}[] = [];
const formatFooterByteSize = (byteSize: number) => `${byteSize} B`;
type AgentSessionPanelProps = Parameters<typeof AgentSessionPanel>[0];

function createAgentSessionPanelHarness(
  props: Partial<AgentSessionPanelProps> & {
    activeSession?: Session | null;
  } = {},
) {
  const { activeSession = null, ...panelProps } = props;
  const scrollContainerRef = { current: document.createElement("section") };
  const conversationSearchMatchedItemKeys = new Set<string>();

  syncComposerSessionsStore({
    sessions: activeSession ? [activeSession] : [],
    draftsBySessionId: {},
    draftAttachmentsBySessionId: {},
  });

  return (overrides: Partial<AgentSessionPanelProps> = {}) => {
    const props: AgentSessionPanelProps = {
      paneId: "pane-1", viewMode: "session", activeSessionId: activeSession?.id ?? null,
      isLoading: false, isUpdating: false, commandMessages: [], diffMessages: [], scrollContainerRef,
      onApprovalDecision: () => {}, onUserInputSubmit: async () => {}, onMcpElicitationSubmit: () => {},
      onCodexAppRequestSubmit: () => {}, onCancelQueuedPrompt: () => {}, onSessionSettingsChange: () => {},
      conversationSearchQuery: "", conversationSearchMatchedItemKeys, conversationSearchActiveItemKey: null,
      onConversationSearchItemMount: () => {}, renderCommandCard: () => null, renderDiffCard: () => null,
      renderMessageCard: message => <article className="message-card">{message.id}</article>,
      renderPromptSettings: () => null, ...panelProps, ...overrides,
    };
    return <>
      <AgentSessionPanel {...props} />
      {props.viewMode === "session" && <SessionQueueStatus {...props} />}
    </>;
  };
}

function renderSessionPanelWithDefaults(
  props: Partial<AgentSessionPanelProps> & {
    activeSession?: Session | null;
  },
) {
  return render(createAgentSessionPanelHarness(props)());
}

function advanceDeliveryNotice(ms = 5000) {
  act(() => vi.advanceTimersByTime(ms));
}

function publishSessions(sessions: Session[]) {
  act(() => {
    syncComposerSessionsStore({ sessions, draftsBySessionId: {}, draftAttachmentsBySessionId: {} });
  });
}

function renderNavigableMessageCard(message: Message) {
  return (
    <>
      <MessageCard
        message={message}
        onApprovalDecision={() => {}}
        onUserInputSubmit={async () => {}}
        onCodexAppRequestSubmit={() => {}}
      />
      <span>{message.id}</span>
    </>
  );
}

afterEach(() => {
  act(() => {
    resetSessionStoreForTesting();
  });
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

function stubResolvedAgentCommand(response: {
  name: string;
  source: string;
  kind: "promptTemplate" | "nativeSlash";
  visiblePrompt: string;
  expandedPrompt?: string | null;
  title?: string | null;
  delegation?: {
    mode?: "reviewer" | "explorer" | "worker";
    title?: string | null;
    writePolicy?:
      | { kind: "readOnly" }
      | { kind: "sharedWorktree"; ownedPaths: string[] }
      | {
          kind: "isolatedWorktree";
          ownedPaths: string[];
          worktreePath?: string;
        };
  } | null;
}) {
  const fetchMock = vi.fn(
    async (_input: RequestInfo | URL, _init?: RequestInit) => {
      return new Response(JSON.stringify(response), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    },
  );
  vi.stubGlobal("fetch", fetchMock);
  return fetchMock;
}

function lastJsonRequestBody(
  fetchMock: ReturnType<typeof stubResolvedAgentCommand>,
) {
  const lastCall = fetchMock.mock.calls[fetchMock.mock.calls.length - 1];
  const init = lastCall?.[1] as RequestInit | undefined;
  return JSON.parse(String(init?.body ?? "{}")) as unknown;
}

describe("AgentSessionPanel conversation caching", () => {
  // jsdom has no layout. Present each observed label unless the test drives
  // a clipped list explicitly.
  beforeEach(() => {
    vi.stubGlobal("IntersectionObserver", class {
      constructor(private readonly notify: (entries: Partial<IntersectionObserverEntry>[]) => void) {}
      observe(target: Element) {
        this.notify([{ target, boundingClientRect: new DOMRect(0, 0, 156, 18), isIntersecting: true, intersectionRatio: 1 }]);
      }
      disconnect() {}
    });
  });

  it.each(["before", "after"] as const)("keeps the settled delivery readable when it resolves %s the list opens", settlement => {
    vi.useFakeTimers();
    const reports = new Map<Element, (ratio: number) => void>();
    vi.stubGlobal("IntersectionObserver", class {
      constructor(private readonly notify: (entries: Partial<IntersectionObserverEntry>[]) => void) {}
      observe(target: Element) {
        reports.set(target, ratio => this.notify([{
          target, boundingClientRect: new DOMRect(0, 0, 156, 18), isIntersecting: ratio > 0, intersectionRatio: ratio,
        }]));
      }
      disconnect() {}
    });
    const session = makeSession("overlapping-deliveries");
    renderSessionPanelWithDefaults({ activeSession: session });
    const first = { promptId: "first", disposition: "ambiguous" as const, attempt: 1 };
    const second = { ...first, promptId: "retired" };
    const queued = [{ id: "first", text: "first", timestamp: "10:00" }];
    publishSessions([{ ...session, pendingPrompts: queued, promptDeliveries: [first, second] }]);
    advanceDeliveryNotice();
    const [firstLabel, secondLabel] = screen.getAllByText("Delivery outcome unknown");
    act(() => { reports.get(firstLabel)?.(1); reports.get(secondLabel)?.(0.5); });
    advanceDeliveryNotice();
    const settle = () => publishSessions([{ ...session, pendingPrompts: queued,
      promptDeliveries: [first, { ...second, disposition: "accepted" }] }]);
    if (settlement === "before") settle();
    fireEvent.click(screen.getByRole("button", { name: "2 notices" }));
    act(() => reports.get(secondLabel)?.(1));
    if (settlement === "after") settle();
    advanceDeliveryNotice(4999);
    expect(secondLabel).toBeInTheDocument();
    expect(secondLabel).toHaveTextContent(/was uncertain.*accepted/i);
    advanceDeliveryNotice(1);
    expect(secondLabel).not.toBeInTheDocument();
    expect(firstLabel).toBeInTheDocument();
  });

  it("keeps the empty transcript state when delivery feedback is beside the composer", () => {
    vi.useFakeTimers();
    const session = makeSession("only-notice", {
      messages: [], pendingPrompts: [{ id: "prompt", text: "hello", timestamp: "10:00" }],
      promptDeliveries: [{ promptId: "prompt", disposition: "ambiguous", attempt: 1 }],
    });
    renderSessionPanelWithDefaults({ activeSession: session });
    const emptyState = screen.getByText("Live session is ready");
    advanceDeliveryNotice();
    expect(screen.getByText("Delivery outcome unknown")).toBeVisible();
    expect(emptyState).toBeVisible();
  });

  it("starts the readable interval on a list scroll when the browser has no IntersectionObserver", () => {
    vi.useFakeTimers();
    vi.stubGlobal("IntersectionObserver", undefined);
    const session = makeSession("scrolled-notice", {
      messages: [], pendingPrompts: [{ id: "prompt", text: "hello", timestamp: "10:00" }],
      promptDeliveries: [{ promptId: "prompt", disposition: "ambiguous", attempt: 1 }],
    });
    renderSessionPanelWithDefaults({ activeSession: session });
    advanceDeliveryNotice();
    const label = screen.getByText("Delivery outcome unknown");
    const list = label.closest<HTMLElement>(".queue-status-list")!;
    vi.spyOn(list, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 180, 32));
    vi.spyOn(label, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 4, 156, 18));
    fireEvent.scroll(list);
    publishSessions([{ ...session, pendingPrompts: [] }]);
    advanceDeliveryNotice(4999);
    expect(screen.getByText("Delivery was uncertain")).toBeVisible();
    advanceDeliveryNotice(1);
    expect(screen.queryByLabelText("Prompt delivery status")).toBeNull();
  });

  it("keeps the first delivery in place when it settles ahead of another notice", () => {
    vi.useFakeTimers();
    const prompts = ["first", "second"].map(id => ({ id, text: id, timestamp: "10:00" }));
    const session = makeSession("settled-order", {
      messages: [], pendingPrompts: prompts,
      promptDeliveries: prompts.map(({ id }) => ({ promptId: id, disposition: "ambiguous", attempt: 1 })),
    });
    renderSessionPanelWithDefaults({ activeSession: session });
    advanceDeliveryNotice();
    const [first, second] = screen.getAllByLabelText("Prompt delivery status");
    publishSessions([{ ...session, pendingPrompts: [prompts[1]],
      promptDeliveries: [{ promptId: "first", attempt: 1, disposition: "accepted" }, session.promptDeliveries![1]] }]);
    advanceDeliveryNotice(4999);
    expect(screen.getAllByLabelText("Prompt delivery status")[0]).toBe(first);
    expect(first).toHaveTextContent(/was uncertain.*accepted/i);
    advanceDeliveryNotice(1);
    expect(screen.getByLabelText("Prompt delivery status")).toBe(second);
  });

  it("observes a new ambiguous receipt after the backend retires its queue entry", () => {
    vi.useFakeTimers();
    const entry = { id: "sent", timestamp: "10:00", text: "Current command" };
    const handoff = { promptId: entry.id, attempt: 1, disposition: "handingOff" as const };
    const old = { promptId: "old", attempt: 1, disposition: "ambiguous" as const, reason: "Historical receipt" };
    const session = makeSession("receipt-only", { pendingPrompts: [entry], promptDeliveries: [old, handoff] });
    renderSessionPanelWithDefaults({ activeSession: session });
    const uncertain = { ...handoff, disposition: "ambiguous" as const, reason: "Current attempt" };
    publishSessions([{ ...session, pendingPrompts: [], promptDeliveries: [old, uncertain] }]);
    advanceDeliveryNotice(4999);
    expect(screen.queryByRole("article", { name: "Prompt delivery status" })).toBeNull();
    advanceDeliveryNotice(1);
    const row = screen.getByLabelText("Prompt delivery status");
    expect(row).toHaveTextContent("Delivery outcome unknown");
    expect(row).toHaveTextContent("Current attempt");
    expect(within(row).queryByRole("button")).toBeNull();
    publishSessions([{ ...session, pendingPrompts: [], promptDeliveries: [old, { ...handoff, disposition: "accepted" }] }]);
    advanceDeliveryNotice(4999);
    expect(row).toHaveTextContent(/was uncertain.*accepted/i);
    advanceDeliveryNotice(1);
    expect(screen.queryByLabelText("Prompt delivery status")).toBeNull();
    const retry = { ...uncertain, attempt: 2 };
    publishSessions([{ ...session, pendingPrompts: [], promptDeliveries: [old, retry] }]);
    advanceDeliveryNotice(4999);
    publishSessions([{ ...session, pendingPrompts: [], promptDeliveries: [old, { ...retry, disposition: "accepted" }] }]);
    advanceDeliveryNotice();
    expect(screen.queryByLabelText("Prompt delivery status")).toBeNull();
  });

  it("observes the first live receipt after a bounded tail with no delivery history", () => {
    vi.useFakeTimers();
    const tail = makeSession("bounded-tail", {
      messages: makeTextMessages(1), messageStartIndex: 20, messageCount: 21,
      messagesLoaded: false, hasOlderHistory: true,
    });
    renderSessionPanelWithDefaults({ activeSession: tail });
    const receipt = { promptId: "retired", attempt: 1, disposition: "ambiguous" as const };
    publishSessions([{ ...tail, promptDeliveries: [receipt] }]);
    advanceDeliveryNotice(4999);
    expect(screen.queryByLabelText("Prompt delivery status")).toBeNull();
    advanceDeliveryNotice(1);
    expect(screen.getByLabelText("Prompt delivery status")).toHaveTextContent("Delivery outcome unknown");
  });

  it("clears a retired receipt after its reading interval while the server retains it", () => {
    vi.useFakeTimers();
    const session = makeSession("retired-reading");
    const receipt = { promptId: "retired", attempt: 1, disposition: "ambiguous" as const };
    const update = { ...session, promptDeliveries: [receipt] };
    renderSessionPanelWithDefaults({ activeSession: session });
    publishSessions([update]);
    advanceDeliveryNotice();
    const row = screen.getByLabelText("Prompt delivery status");
    advanceDeliveryNotice(4999);
    expect(row).toBeInTheDocument();
    expect(row).toHaveTextContent("Delivery outcome unknown");
    advanceDeliveryNotice(1);
    expect(screen.queryByLabelText("Prompt delivery status")).toBeNull();
    publishSessions([{ ...update, promptDeliveries: [{ ...receipt, reason: "Later detail" }] }]);
    advanceDeliveryNotice();
    expect(screen.queryByLabelText("Prompt delivery status")).toBeNull();
  });

  it("keeps a queued prompt mounted and updates Cancel when only its delivery receipt changes", () => {
    vi.useFakeTimers();
    const prompt = { id: "head", timestamp: "10:00", text: "Original queued command" };
    const session = makeSession("handoff-geometry", { pendingPrompts: [prompt] });
    const onCancelQueuedPrompt = vi.fn();
    renderSessionPanelWithDefaults({ activeSession: session, onCancelQueuedPrompt });
    const body = screen.getByText(prompt.text);
    const cancel = screen.getByRole("button", { name: "Cancel queued prompt" });
    const transition = (disposition: "pending" | "handingOff") => publishSessions([{
      ...session, promptDeliveries: [{ promptId: prompt.id, attempt: 1, disposition }],
    }]);
    transition("pending");
    transition("handingOff");
    expect(screen.getByText(prompt.text)).toBe(body);
    expect(cancel).toBeDisabled();
    fireEvent.click(cancel);
    expect(onCancelQueuedPrompt).not.toHaveBeenCalled();
    advanceDeliveryNotice();
    expect(within(screen.getByLabelText("Prompt delivery status")).queryByRole("button", { name: "Show prompt" })).toBeNull();
    transition("pending");
    expect(screen.getByText(prompt.text)).toBe(body);
    expect(cancel).toBeEnabled();
    fireEvent.click(cancel);
    expect(onCancelQueuedPrompt).toHaveBeenCalledWith(session.id, prompt.id);
  });

  it("treats hydrated unqueued receipts as history and shows a later ambiguous attempt", () => {
    vi.useFakeTimers();
    const summary = makeSession("receipt-history", {
      messages: [], messagesLoaded: true, promptHistoryRedacted: true,
    });
    renderSessionPanelWithDefaults({ activeSession: summary });
    const old = { promptId: "old", attempt: 1, disposition: "ambiguous" as const };
    const full = { ...summary, promptHistoryRedacted: false, promptDeliveries: [old] };
    publishSessions([full]);
    advanceDeliveryNotice();
    publishSessions([{ ...full, promptDeliveries: [{ ...old, reason: "Details reloaded" }] }]);
    advanceDeliveryNotice();
    expect(screen.queryByLabelText("Prompt delivery status")).toBeNull();
    publishSessions([{ ...full, promptDeliveries: [{ ...old, attempt: 2, reason: "New attempt" }] }]);
    advanceDeliveryNotice();
    expect(screen.getByLabelText("Prompt delivery status")).toHaveTextContent("New attempt");
  });

  it("does not announce a dismissed live delivery again when only its receipt remains", () => {
    vi.useFakeTimers();
    const session = makeSession("dismiss-current", { messages: [], pendingPrompts: [] });
    const prompt = { id: "current", text: "test", timestamp: "10:00" };
    const receipt = { promptId: prompt.id, attempt: 1, disposition: "ambiguous" as const };
    const retired = { ...session, promptDeliveries: [receipt] };
    renderSessionPanelWithDefaults({ activeSession: session,
      onCancelQueuedPrompt: () => publishSessions([retired]) });
    publishSessions([{ ...retired, pendingPrompts: [prompt] }]);
    advanceDeliveryNotice();
    fireEvent.click(screen.getByRole("button", { name: "Dismiss" }));
    expect(screen.queryByLabelText("Prompt delivery status")).toBeNull();
    advanceDeliveryNotice();
    expect(screen.queryByLabelText("Prompt delivery status")).toBeNull();
  });

  it("resets the notice list when the user collapses it or only one notice remains", () => {
    const prompts = ["first", "second"].map(id => ({ id, text: id, timestamp: "10:00" }));
    const session = makeSession("notice-list", {
      messages: [], pendingPrompts: prompts,
      promptDeliveries: prompts.map(({ id }) => ({ promptId: id, disposition: "accepted", attempt: 1 })),
    });
    renderSessionPanelWithDefaults({ activeSession: session });
    fireEvent.click(screen.getAllByRole("button", { name: "Show prompt" })[0]);
    const collapse = screen.getByRole("button", { name: "Collapse" });
    expect(collapse).toHaveAttribute("aria-expanded", "true");
    fireEvent.click(collapse);
    expect(screen.getAllByRole("button", { name: "Show prompt" })).toHaveLength(2);
    expect(screen.getByRole("button", { name: "2 notices" })).toHaveAttribute("aria-expanded", "false");
    fireEvent.click(screen.getByRole("button", { name: "2 notices" }));
    publishSessions([{ ...session, pendingPrompts: [prompts[0]] }]);
    publishSessions([session]);
    expect(screen.getByRole("button", { name: "2 notices" })).toHaveAttribute("aria-expanded", "false");
  });

  it("shows Resume only when the stopped queue contains a confirmed prompt", () => {
    const stopped = makeSession("session-enter", {
      status: "idle", queuePaused: true, preview: "Turn stopped by user.",
    });
    const onResumeSessionQueue = vi.fn();
    renderSessionPanelWithDefaults({ activeSession: stopped, onResumeSessionQueue });
    const prompt = { id: "optimistic-send-1", localOnly: true, timestamp: "10:01", text: "New command" };
    publishSessions([{ ...stopped, pendingPrompts: [prompt] }]);
    expect(screen.getByText("New command")).toBeVisible();
    expect(screen.queryByRole("button", { name: "Resume queued prompts" })).toBeNull();

    publishSessions([{ ...stopped, pendingPrompts: [{ ...prompt, id: "confirmed", localOnly: false }] }]);
    fireEvent.click(screen.getByRole("button", { name: "Resume queued prompts" }));
    expect(onResumeSessionQueue).toHaveBeenCalledWith(stopped.id);
  });

  it("restores Resume when a Human promotion returns unsent beside an unrelated unknown", () => {
    const onResumeSessionQueue = vi.fn();
    const human = { id: "human", timestamp: "10:00", text: "Original queued Human" };
    const unknown = { promptId: "older", disposition: "ambiguous" as const, attempt: 1 };
    const active = makeSession("session-rollback", {
      status: "active",
      pendingPrompts: [human],
      promptDeliveries: [unknown, { promptId: human.id, disposition: "ambiguous", attempt: 0 }],
    });
    renderSessionPanelWithDefaults({ activeSession: active, onResumeSessionQueue });
    expect(screen.queryByRole("button", { name: "Resume queued prompts" })).toBeNull();

    publishSessions([{ ...active, status: "error", queuePaused: true, promptDeliveries: [unknown] }]);
    fireEvent.click(screen.getByRole("button", { name: "Resume queued prompts" }));
    expect(onResumeSessionQueue).toHaveBeenCalledExactlyOnceWith(active.id);
  });

  it("keeps a resolved ambiguous delivery readable for five seconds from first display", () => {
    vi.useFakeTimers();
    const prompt = { id: "unsure", text: "Check this", timestamp: "10:00" };
    const session = makeSession("session-read", {
      pendingPrompts: [prompt],
      promptDeliveries: [{ promptId: prompt.id, attempt: 1, disposition: "ambiguous" }],
    });
    renderSessionPanelWithDefaults({ activeSession: session });
    advanceDeliveryNotice(4999);
    expect(screen.queryByLabelText("Prompt delivery status")).toBeNull();
    advanceDeliveryNotice(1);
    expect(screen.getByText("Delivery outcome unknown")).toBeVisible();
    publishSessions([{ ...session, pendingPrompts: [],
      promptDeliveries: [{ promptId: prompt.id, attempt: 1, disposition: "accepted" }] }]);
    advanceDeliveryNotice(4999);
    expect(screen.getByLabelText("Prompt delivery status")).toHaveTextContent(/was uncertain.*accepted/i);
    advanceDeliveryNotice(1);
    expect(screen.queryByLabelText("Prompt delivery status")).toBeNull();
  });

  it("does not render a queued prompt once the matching message is visible", () => {
    const activeSession = makeSession("session-a", {
      messages: [
        {
          id: "queued-prompt",
          type: "text",
          timestamp: "10:00",
          author: "you",
          text: "Queued prompt body",
        },
      ],
      pendingPrompts: [
        {
          id: "queued-prompt",
          timestamp: "10:00",
          text: "Queued prompt body",
        },
      ],
    });

    renderSessionPanelWithDefaults({ activeSession });

    expect(screen.getByText("queued-prompt")).toBeInTheDocument();
    expect(screen.queryByText("Queued prompt body")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Cancel queued prompt" }),
    ).not.toBeInTheDocument();
  });

  it("renders no queue row for brief ambiguity and shows the settled status immediately", () => {
    vi.useFakeTimers();
    const activeSession = makeSession("session-brief", {
      messages: [{ id: "prompt", type: "text", author: "you", timestamp: "10:00", text: "Sent prompt" }],
      pendingPrompts: [{ id: "prompt", timestamp: "10:00", text: "Sent prompt" }],
      promptDeliveries: [{ promptId: "prompt", disposition: "ambiguous", attempt: 1 }],
    });
    const { container } = renderSessionPanelWithDefaults({
      activeSession,
      renderMessageCard: message => <article>{message.type === "text" ? message.text : message.id}</article>,
    });

    advanceDeliveryNotice(4999);
    expect(screen.getByText("Sent prompt")).toBeVisible();
    expect(screen.queryByLabelText("Prompt delivery status")).not.toBeInTheDocument();
    expect(container.querySelector(".conversation-queued-tail")).not.toBeInTheDocument();

    publishSessions([{
      ...activeSession,
      promptDeliveries: [{ promptId: "prompt", disposition: "accepted", attempt: 1 }],
    }]);
    expect(screen.getByText("Prompt accepted by provider")).toBeVisible();
    advanceDeliveryNotice();
    expect(screen.queryByText("Delivery outcome unknown")).not.toBeInTheDocument();
  });

  it("holds a shown delivery notice after clearing and keeps a still-active notice visible", () => {
    vi.useFakeTimers();
    const activeSession = makeSession("session-handoff", {
      status: "idle",
      messages: [{ id: "durable", type: "text", author: "assistant", timestamp: "10:00", text: "Durable answer" }],
      pendingPrompts: [{ id: "handoff", timestamp: "10:01", text: "Prompt" }],
      promptDeliveries: [{ promptId: "handoff", disposition: "handingOff", attempt: 1 }],
    });
    renderSessionPanelWithDefaults({
      activeSession,
      renderMessageCard: message => <article>{message.type === "text" ? message.text : message.id}</article>,
    });
    const durable = screen.getByText("Durable answer");
    advanceDeliveryNotice(4999);
    expect(screen.queryByLabelText("Prompt delivery status")).not.toBeInTheDocument();
    advanceDeliveryNotice(1);
    expect(screen.getByText("Prompt handoff in progress")).toBeVisible();

    const cleared = { ...activeSession, pendingPrompts: [], promptDeliveries: [] };
    advanceDeliveryNotice(500);
    publishSessions([cleared]);
    advanceDeliveryNotice(4499);
    expect(screen.getByText("Prompt handoff ended")).toBeVisible();
    expect(screen.getByText("Durable answer")).toBe(durable);
    advanceDeliveryNotice(1);
    expect(screen.queryByLabelText("Prompt delivery status")).not.toBeInTheDocument();

    publishSessions([activeSession]);
    advanceDeliveryNotice();
    advanceDeliveryNotice(5000);
    expect(screen.getByText("Prompt handoff in progress")).toBeVisible();
    publishSessions([cleared]);
    expect(screen.queryByLabelText("Prompt delivery status")).not.toBeInTheDocument();
  });

  it("keeps durable Engram history and approval actions available while a notice is delayed", () => {
    vi.useFakeTimers();
    const onApprovalDecision = vi.fn();
    const activeSession = makeSession("session-approval", {
      status: "approval",
      messages: [
        { id: "engram-history", type: "engramControl", author: "assistant", timestamp: "10:00",
          schemaVersion: 1, stage: "checkpoint", assurance: "recorded", decision: "grant",
          dispatch: "sent_on_grant", latencyMs: { total: 0 }, failMode: "shadow" },
        { id: "approval", type: "approval", author: "assistant", timestamp: "10:01",
          title: "Approval needed", command: "Get-Location", detail: "Check location", decision: "pending" },
      ],
      pendingPrompts: [{ id: "handoff", timestamp: "10:02", text: "Prompt" }],
      promptDeliveries: [{ promptId: "handoff", disposition: "handingOff", attempt: 1 }],
    });
    renderSessionPanelWithDefaults({
      activeSession,
      onApprovalDecision,
      renderMessageCard: message => <MessageCard message={message} onApprovalDecision={onApprovalDecision}
        onUserInputSubmit={async () => {}} />,
    });
    expect(screen.getByText("Turn checkpointed")).toBeVisible();
    fireEvent.click(screen.getByRole("button", { name: "Approve" }));
    expect(onApprovalDecision).toHaveBeenCalledWith("approval", "accepted");
    expect(screen.queryByLabelText("Prompt delivery status")).not.toBeInTheDocument();
  });

  it("keeps the held row accurate when a handoff returns its prompt to the queue", () => {
    vi.useFakeTimers();
    const activeSession = makeSession("session-rejected-handoff", {
      status: "idle",
      pendingPrompts: [{ id: "handoff", timestamp: "10:01", text: "Retryable prompt" }],
      promptDeliveries: [{ promptId: "handoff", disposition: "handingOff", attempt: 1 }],
    });
    renderSessionPanelWithDefaults({ activeSession });
    advanceDeliveryNotice();
    expect(screen.getByText("Prompt handoff in progress")).toBeVisible();
    publishSessions([{
      ...activeSession,
      promptDeliveries: [{ promptId: "handoff", disposition: "pending", attempt: 1, reason: "Provider rejected handoff before write" }],
    }]);

    expect(screen.getByText("Retryable prompt")).toBeVisible();
    expect(screen.getByRole("button", { name: "Cancel queued prompt" })).toBeEnabled();
    expect(screen.queryByText("Prompt handoff in progress")).not.toBeInTheDocument();
    const row = screen.getByLabelText("Prompt delivery status");
    expect(row).toHaveTextContent("Prompt queued");
    expect(row).toHaveTextContent("Provider rejected handoff before write");
    expect(within(row).queryByRole("button", { name: "Dismiss" })).not.toBeInTheDocument();
    advanceDeliveryNotice(4999);
    expect(row).toBeVisible();
    advanceDeliveryNotice(1);
    expect(row).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Cancel queued prompt" })).toBeEnabled();
  });

  it.each(["ambiguous", "handingOff"] as const)(
    "removes the %s notice immediately when the user dismisses the settled row during the hold",
    disposition => {
      vi.useFakeTimers();
      const activeSession = makeSession("session-dismiss-hold", {
        pendingPrompts: [{ id: "delivery", timestamp: "10:00", text: "Prompt" }],
        promptDeliveries: [{ promptId: "delivery", disposition, attempt: 1 }],
      });
      renderSessionPanelWithDefaults({
        activeSession,
        onCancelQueuedPrompt: () => publishSessions([{ ...activeSession, pendingPrompts: [] }]),
      });
      advanceDeliveryNotice();
      if (disposition === "handingOff") {
        publishSessions([{
          ...activeSession,
          promptDeliveries: [{ promptId: "delivery", disposition: "accepted", attempt: 1 }],
        }]);
      }
      fireEvent.click(screen.getByRole("button", { name: "Dismiss" }));
      expect(screen.queryByLabelText("Prompt delivery status")).not.toBeInTheDocument();
    },
  );

  it("does not reopen a completed hold when the reason updates as the timer expires", () => {
    vi.useFakeTimers();
    const delivery = { promptId: "delivery", disposition: "ambiguous" as const, attempt: 1 };
    const activeSession = makeSession("session-hold-race", {
      pendingPrompts: [{ id: "delivery", timestamp: "10:00", text: "Prompt" }],
      promptDeliveries: [{ ...delivery, reason: "Initial reason" }],
    });
    renderSessionPanelWithDefaults({ activeSession });
    advanceDeliveryNotice();
    expect(screen.getByText("Initial reason")).toBeVisible();

    act(() => {
      startTransition(() => { vi.advanceTimersByTime(5000); });
      flushSync(() => syncComposerSessionsStore({
        sessions: [{ ...activeSession, promptDeliveries: [{ ...delivery, reason: "Updated reason" }] }],
        draftsBySessionId: {},
        draftAttachmentsBySessionId: {},
      }));
    });
    expect(screen.getByText("Updated reason")).toBeVisible();
    publishSessions([{ ...activeSession, pendingPrompts: [] }]);
    expect(screen.queryByLabelText("Prompt delivery status")).not.toBeInTheDocument();
  });

  it("keeps observing a delivery while showing an older transcript window", () => {
    vi.useFakeTimers();
    const activeSession = makeSession("session-history-window", {
      messages: [{ id: "historical", type: "text", author: "you", timestamp: "10:00", text: "Earlier prompt" }],
      pendingPrompts: [{ id: "delivery", timestamp: "10:01", text: "Prompt" }],
      promptDeliveries: [{ promptId: "delivery", disposition: "ambiguous", attempt: 1 }],
    });
    renderSessionPanelWithDefaults({ activeSession });
    advanceDeliveryNotice(2000);
    publishSessions([{ ...activeSession, hasNewerHistory: true }]);
    advanceDeliveryNotice(3000);
    expect(screen.queryByLabelText("Prompt delivery status")).not.toBeInTheDocument();
    publishSessions([activeSession]);
    expect(screen.getByText("Delivery outcome unknown")).toBeVisible();
    expect(screen.getByRole("button", { name: "Dismiss" })).toBeEnabled();
  });

  it("shows each continuously ambiguous prompt on its own timer across session updates", () => {
    vi.useFakeTimers();
    const firstPrompt = { id: "first", timestamp: "10:00", text: "First prompt" };
    const secondPrompt = { id: "second", timestamp: "10:01", text: "Second prompt" };
    const firstDelivery = { promptId: "first", disposition: "ambiguous" as const, attempt: 1, reason: "First reason" };
    const secondDelivery = { promptId: "second", disposition: "ambiguous" as const, attempt: 1, reason: "Second reason" };
    const activeSession = makeSession("session-persistent", {
      pendingPrompts: [firstPrompt],
      promptDeliveries: [firstDelivery],
    });
    renderSessionPanelWithDefaults({ activeSession });
    advanceDeliveryNotice(1000);
    publishSessions([{
      ...activeSession,
      pendingPrompts: [firstPrompt, secondPrompt],
      promptDeliveries: [{ ...firstDelivery }, secondDelivery],
    }]);
    advanceDeliveryNotice(3999);
    expect(screen.queryByLabelText("Prompt delivery status")).not.toBeInTheDocument();
    advanceDeliveryNotice(1);
    expect(screen.getByLabelText("Prompt delivery status")).toHaveTextContent("First reason");
    advanceDeliveryNotice(1000);
    expect(screen.getAllByLabelText("Prompt delivery status")).toHaveLength(2);
    expect(screen.getByText("Second reason")).toBeVisible();
  });

  it("restarts the delay when a delivery disappears, its attempt changes, or its session changes", () => {
    vi.useFakeTimers();
    const delivery = { promptId: "shared-id", disposition: "ambiguous" as const, attempt: 1 };
    const sessionA = makeSession("session-a", {
      pendingPrompts: [{ id: delivery.promptId, timestamp: "10:00", text: "Prompt A" }],
      promptDeliveries: [delivery],
    });
    const sessionB = { ...sessionA, id: "session-b" };
    const panel = createAgentSessionPanelHarness({ activeSession: sessionA });
    publishSessions([sessionA, sessionB]);
    const { rerender } = render(panel());

    advanceDeliveryNotice(2000);
    publishSessions([{ ...sessionA, pendingPrompts: [] }, sessionB]);
    publishSessions([sessionA, sessionB]);
    advanceDeliveryNotice(1000);
    expect(screen.queryByLabelText("Prompt delivery status")).not.toBeInTheDocument();

    publishSessions([{ ...sessionA, promptDeliveries: [{ ...delivery, attempt: 2 }] }, sessionB]);
    advanceDeliveryNotice(2000);
    expect(screen.queryByLabelText("Prompt delivery status")).not.toBeInTheDocument();

    rerender(panel({ activeSessionId: sessionB.id }));
    advanceDeliveryNotice(1000);
    expect(screen.queryByLabelText("Prompt delivery status")).not.toBeInTheDocument();
    advanceDeliveryNotice(4000);
    expect(screen.getByText("Delivery outcome unknown")).toBeVisible();
  });

  it.each(["ambiguous", "accepted", "handingOff"] as const)(
    "shows canonical %s delivery without a replay or cancellation action",
    disposition => {
      if (disposition !== "accepted") vi.useFakeTimers();
      const activeSession = makeSession("session-history", {
        status: "idle", queuePaused: true,
        messages: [{ id: "history", type: "text", author: "you", timestamp: "10:00", text: "Original exact prompt" }],
        pendingPrompts: [{ id: "history", timestamp: "10:00", text: "Original exact prompt", isEngramRetained: true, engramInterrupted: true }],
        promptDeliveries: [{ promptId: "history", disposition, attempt: 1, reason: "Retained delivery evidence" }],
      });
      renderSessionPanelWithDefaults({ activeSession,
        renderMessageCard: message => <article>{message.type === "text" ? message.text : message.id}</article>,
        onResumeSessionQueue: vi.fn(), onCancelQueuedPrompt: vi.fn(),
      });
      if (disposition !== "accepted") advanceDeliveryNotice();
      expect(screen.getAllByText("Original exact prompt")).toHaveLength(1);
      const row = screen.getByLabelText("Prompt delivery status");
      expect(row).toHaveTextContent("Retained delivery evidence");
      expect(within(row).queryByRole("button", { name: "Show prompt" })).not.toBeInTheDocument();
      expect(screen.queryByRole("button", { name: /Resume queued prompts|Cancel retained prompt|Cancel queued prompt/ })).not.toBeInTheDocument();
    },
  );

  it.each([
    ["ambiguous", "Delivery outcome unknown"],
    ["accepted", "Prompt accepted by provider"],
  ] as const)(
    "shows and dismisses a compact %s delivery row",
    async (disposition, label) => {
      if (disposition === "ambiguous") vi.useFakeTimers();
      const onResumeSessionQueue = vi.fn();
      const onCancelQueuedPrompt = vi.fn();
      renderSessionPanelWithDefaults({
        activeSession: makeSession("session-history", {
          status: "idle", queuePaused: false, messages: [],
          pendingPrompts: [{ id: "history", timestamp: "10:00", text: "Original exact prompt" }],
          promptDeliveries: [{ promptId: "history", disposition, attempt: 1 }],
        }),
        onResumeSessionQueue, onCancelQueuedPrompt,
      });
      if (disposition === "ambiguous") {
        advanceDeliveryNotice();
        vi.useRealTimers();
      }
      const user = userEvent.setup();
      const row = within(screen.getByLabelText("Prompt delivery status"));
      expect(row.getByText(label)).toBeInTheDocument();
      expect(row.getByText("This delivery record does not authorize sending the prompt again.")).toBeInTheDocument();
      expect(row.queryByText("Original exact prompt")).not.toBeInTheDocument();
      const toggle = row.getByRole("button", { name: "Show prompt" });
      expect(toggle).toHaveAttribute("aria-expanded", "false");
      act(() => toggle.focus());
      await user.keyboard("{Enter}");
      expect(row.getByRole("button", { name: "Hide prompt" })).toHaveAttribute("aria-expanded", "true");
      expect(row.getByText("Original exact prompt")).toBeVisible();
      await user.click(row.getByRole("button", { name: "Hide prompt" }));
      expect(row.queryByText("Original exact prompt")).not.toBeInTheDocument();
      expect(onCancelQueuedPrompt).not.toHaveBeenCalled();
      const dismiss = row.getByRole("button", { name: "Dismiss" });
      expect(dismiss).toHaveAttribute(
        "title",
        "Remove this row from the queue. The prompt is never sent again; its delivery record stays.",
      );
      fireEvent.click(dismiss);
      expect(onCancelQueuedPrompt).toHaveBeenCalledWith("session-history", "history");
      expect(onResumeSessionQueue).not.toHaveBeenCalled();
    },
  );

  it("reveals the full delivery reason on keyboard focus or hover", async () => {
    vi.useFakeTimers();
    const reason = "Earlier provider delivery could not be established; this historical queue entry will not be replayed.";
    renderSessionPanelWithDefaults({
      activeSession: makeSession("session-reason", {
        status: "idle", messages: [],
        pendingPrompts: [{ id: "history", timestamp: "10:00", text: "Original prompt" }],
        promptDeliveries: [{ promptId: "history", disposition: "ambiguous", attempt: 1, reason }],
      }),
    });
    advanceDeliveryNotice();
    vi.useRealTimers();
    const user = userEvent.setup();
    const row = within(screen.getByLabelText("Prompt delivery status"));
    const reasonText = row.getByText(reason);
    const list = reasonText.closest<HTMLElement>(".queue-status-list")!;
    vi.spyOn(list, "clientHeight", "get").mockReturnValue(32);
    vi.spyOn(reasonText.parentElement!, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 1, 100, 20));
    expect(screen.queryByRole("tooltip", { hidden: true })).not.toBeInTheDocument();
    act(() => row.getByRole("button", { name: "Show prompt" }).focus());
    await user.tab();
    expect(document.activeElement).toContainElement(reasonText);
    expect(screen.getByRole("tooltip", { hidden: true })).toHaveTextContent(reason);
    expect(row.queryByText("Original prompt")).not.toBeInTheDocument();
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("tooltip", { hidden: true })).not.toBeInTheDocument();
    await user.tab();
    const dismiss = row.getByRole("button", { name: "Dismiss" });
    expect(dismiss).toHaveFocus();
    await user.hover(reasonText);
    const tooltip = screen.getByRole("tooltip", { hidden: true });
    expect(tooltip).toHaveTextContent(reason);
    fireEvent.mouseOut(reasonText, { relatedTarget: tooltip });
    fireEvent.mouseOver(tooltip, { relatedTarget: reasonText });
    expect(tooltip).toBeInTheDocument();
    await user.keyboard("{Escape}");
    expect(tooltip).not.toBeInTheDocument();
    expect(dismiss).toHaveFocus();
  });

  it("closes the tooltip and releases Escape when the focused reason scrolls out of the queue notices", async () => {
    vi.useFakeTimers();
    const onEscape = vi.fn();
    const reason = "Earlier delivery could not be established.";
    const panel = createAgentSessionPanelHarness({
      activeSession: makeSession("session-reason-scroll", {
        status: "idle", messages: [],
        pendingPrompts: [{ id: "history", timestamp: "10:00", text: "Original prompt" }],
        promptDeliveries: [{ promptId: "history", disposition: "ambiguous", attempt: 1, reason }],
      }),
    });
    render(
      <div className="message-stack" data-testid="transcript" onKeyDown={event => {
        if (event.key === "Escape") onEscape();
      }}>
        {panel()}
      </div>,
    );
    advanceDeliveryNotice();
    vi.useRealTimers();
    const user = userEvent.setup();
    const scrollport = screen.getByLabelText("Prompt delivery status").closest<HTMLElement>(".queue-status-list")!;
    const trigger = screen.getByText(reason).parentElement!;
    vi.spyOn(scrollport, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 20, 300, 100));
    vi.spyOn(scrollport, "clientHeight", "get").mockReturnValue(100);
    const bounds = vi.spyOn(trigger, "getBoundingClientRect").mockReturnValue(new DOMRect(30, 40, 200, 18));

    act(() => trigger.focus());
    const tooltip = screen.getByRole("tooltip", { hidden: true });
    expect(tooltip).toHaveTextContent(reason);

    bounds.mockReturnValue(new DOMRect(30, 110, 200, 18));
    fireEvent.scroll(scrollport);
    expect(tooltip).toBeInTheDocument();

    bounds.mockReturnValue(new DOMRect(30, 121, 200, 18));
    fireEvent.scroll(scrollport);
    expect(tooltip).not.toBeInTheDocument();
    expect(trigger).toHaveFocus();
    await user.keyboard("{Escape}");
    expect(onEscape).toHaveBeenCalledOnce();
  });

  it("offers no Dismiss on an in-flight handingOff row", () => {
    vi.useFakeTimers();
    renderSessionPanelWithDefaults({
      activeSession: makeSession("session-handoff", {
        status: "idle", queuePaused: false, messages: [],
        pendingPrompts: [{ id: "inflight", timestamp: "10:00", text: "Handing off" }],
        promptDeliveries: [{ promptId: "inflight", disposition: "handingOff", attempt: 1 }],
      }),
      onResumeSessionQueue: vi.fn(), onCancelQueuedPrompt: vi.fn(),
    });
    advanceDeliveryNotice();
    const row = within(screen.getByLabelText("Prompt delivery status"));
    expect(row.getByText("Prompt handoff in progress")).toBeInTheDocument();
    expect(row.queryByRole("button", { name: "Dismiss" })).not.toBeInTheDocument();
  });

  it("keeps an unknown original passive while generic Resume targets the ordinary queue", () => {
    vi.useFakeTimers();
    const onResumeSessionQueue = vi.fn();
    const onCancelQueuedPrompt = vi.fn();
    renderSessionPanelWithDefaults({
      activeSession: makeSession("session-mixed", {
        status: "idle", queuePaused: true, messages: [],
        pendingPrompts: [
          { id: "unknown-a", timestamp: "10:00", text: "Original unknown A", isEngramRetained: true, engramInterrupted: true },
          { id: "unsent-b", timestamp: "10:01", text: "Proven unsent B" },
        ],
        promptDeliveries: [
          { promptId: "unknown-a", disposition: "ambiguous", attempt: 1 },
          { promptId: "unsent-b", disposition: "pending", attempt: 1 },
        ],
      }), onResumeSessionQueue, onCancelQueuedPrompt,
    });
    expect(screen.getByRole("button", { name: "Resume queued prompts" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "Cancel queued prompt" })).toBeEnabled();
    advanceDeliveryNotice();
    const row = within(screen.getByLabelText("Prompt delivery status"));
    expect(row.queryByText("Original unknown A")).not.toBeInTheDocument();
    fireEvent.click(row.getByRole("button", { name: "Show prompt" }));
    expect(row.getByText("Original unknown A")).toBeVisible();
    expect(row.queryByRole("button", { name: /Resume|Cancel/ })).not.toBeInTheDocument();
    expect(screen.getByText("1 prompt waiting. Send a new prompt or resume the queue to continue.")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Resume queued prompts" }));
    expect(onResumeSessionQueue).toHaveBeenCalledWith("session-mixed");
    fireEvent.click(screen.getByRole("button", { name: "Cancel queued prompt" }));
    expect(onCancelQueuedPrompt).toHaveBeenCalledWith("session-mixed", "unsent-b");
  });

  it("keeps old retained flags diagnostic while a proven-unsent prompt uses ordinary controls", () => {
    renderSessionPanelWithDefaults({ activeSession: makeSession("session-pending", {
      status: "idle", queuePaused: true, messages: [],
      pendingPrompts: [{ id: "pending", timestamp: "10:00", text: "Ordinary pending content", isEngramRetained: true, engramInterrupted: true }],
      promptDeliveries: [{ promptId: "pending", disposition: "pending", attempt: 1 }],
    }), onResumeSessionQueue: vi.fn() });
    expect(screen.queryByText("Prompt retained")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Resume queued prompts" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "Cancel queued prompt" })).toBeEnabled();
  });

  it("registers and highlights a canonical unknown prompt without a resident body", () => {
    vi.useFakeTimers();
    const onConversationSearchItemMount = vi.fn();
    renderSessionPanelWithDefaults({ activeSession: makeSession("session-search", {
      status: "idle", messages: [],
      pendingPrompts: [{ id: "search-target", timestamp: "10:00", text: "Searchable original prompt" }],
      promptDeliveries: [{ promptId: "search-target", disposition: "ambiguous", attempt: 1 }],
    }), conversationSearchQuery: "original",
      conversationSearchMatchedItemKeys: new Set(["pendingPrompt:search-target"]),
      conversationSearchActiveItemKey: "pendingPrompt:search-target", onConversationSearchItemMount });
    expect(onConversationSearchItemMount).not.toHaveBeenCalled();
    advanceDeliveryNotice();
    expect(onConversationSearchItemMount).toHaveBeenCalledWith("pendingPrompt:search-target", expect.any(HTMLElement));
    const slot = document.querySelector('[data-session-search-item-key="pendingPrompt:search-target"]');
    expect(slot).toHaveClass("session-search-hit", "session-search-hit-active");
    expect(slot?.querySelector("mark.search-highlight.is-active")).toHaveTextContent("original");
  });

  it("reveals an already mounted delivery match before scroll and reopens it for a new query", async () => {
    vi.useFakeTimers();
    const itemKey = "pendingPrompt:search-target";
    const panel = createAgentSessionPanelHarness({
      activeSession: makeSession("session-search", {
        status: "idle", messages: [],
        pendingPrompts: [{ id: "search-target", timestamp: "10:00", text: "Searchable original prompt" }],
        promptDeliveries: [{ promptId: "search-target", disposition: "ambiguous", attempt: 1 }],
      }),
      conversationSearchMatchedItemKeys: new Set([itemKey]),
    });
    const matchesInLayout = vi.fn();

    function SearchHarness({ query, active }: { query: string; active: boolean }) {
      useLayoutEffect(() => {
        if (active) {
          const slot = document.querySelector(`[data-session-search-item-key="${itemKey}"]`);
          matchesInLayout(slot?.querySelector("mark.search-highlight.is-active")?.textContent);
        }
      }, [query, active]);
      return panel({
        conversationSearchQuery: query,
        conversationSearchActiveItemKey: active ? itemKey : null,
      });
    }

    const { rerender } = render(<SearchHarness query="original" active={false} />);
    advanceDeliveryNotice();
    vi.useRealTimers();
    const user = userEvent.setup();
    const row = screen.getByLabelText("Prompt delivery status");
    expect(row.closest(".message-slot")).toHaveClass("session-search-hit");
    expect(within(row).getByRole("button", { name: "Show prompt" })).toHaveAttribute("aria-expanded", "false");

    rerender(<SearchHarness query="original" active />);
    expect(screen.getByLabelText("Prompt delivery status")).toBe(row);
    expect(matchesInLayout).toHaveBeenLastCalledWith("original");
    await user.click(within(row).getByRole("button", { name: "Hide prompt" }));
    expect(within(row).getByRole("button", { name: "Show prompt" })).toHaveAttribute("aria-expanded", "false");

    rerender(<SearchHarness query="Searchable" active />);
    expect(matchesInLayout).toHaveBeenLastCalledWith("Searchable");
    expect(within(row).getByRole("button", { name: "Hide prompt" })).toHaveAttribute("aria-expanded", "true");
    rerender(<SearchHarness query="" active={false} />);
    expect(within(row).getByRole("button", { name: "Show prompt" })).toBeVisible();
    await user.click(within(row).getByRole("button", { name: "Show prompt" }));
    rerender(<SearchHarness query="original" active />);
    rerender(<SearchHarness query="" active={false} />);
    expect(within(row).getByRole("button", { name: "Hide prompt" })).toBeVisible();
  });

  it("does not carry deferred transcript cards into an empty active session", async () => {
    const sessionA = makeSession("session-a", {
      messages: [
        {
          author: "assistant",
          id: "message-a",
          text: "Session A transcript",
          timestamp: "10:00",
          type: "text",
        },
      ],
    });
    const sessionB = makeSession("session-b", { messages: [] });
    syncComposerSessionsStore({
      sessions: [sessionA, sessionB],
      draftsBySessionId: {},
      draftAttachmentsBySessionId: {},
    });

    const renderPanel = (activeSessionId: string) => (
      <AgentSessionPanel
        paneId="pane-1"
        viewMode="session"
        activeSessionId={activeSessionId}
        isLoading={false}
        isUpdating={false}
        commandMessages={[]}
        diffMessages={[]}
        scrollContainerRef={{ current: document.createElement("section") }}
        onApprovalDecision={() => {}}
        onUserInputSubmit={async () => {}}
        onMcpElicitationSubmit={() => {}}
        onCodexAppRequestSubmit={() => {}}
        onCancelQueuedPrompt={() => {}}
        onSessionSettingsChange={() => {}}
        conversationSearchQuery=""
        conversationSearchMatchedItemKeys={new Set()}
        conversationSearchActiveItemKey={null}
        onConversationSearchItemMount={() => {}}
        renderCommandCard={() => null}
        renderDiffCard={() => null}
        renderMessageCard={(message) => (
          <article className="message-card">
            {message.type === "text" ? message.text : message.id}
          </article>
        )}
        renderPromptSettings={() => null}
      />
    );

    const { rerender } = render(renderPanel(sessionA.id));
    await waitFor(() => {
      expect(screen.getByText("Session A transcript")).toBeInTheDocument();
    });

    await act(async () => {
      rerender(renderPanel(sessionB.id));
      await Promise.resolve();
    });

    expect(screen.queryByText("Session A transcript")).not.toBeInTheDocument();
    expect(screen.getByText("Live session is ready")).toBeInTheDocument();
  });

  it("keeps pending prompts in the shared live tail without a live turn", () => {
    renderSessionPanelWithDefaults({
      activeSession: makeSession("session-a", {
        messages: [],
        pendingPrompts: [
          {
            id: "pending-prompt-a",
            timestamp: "10:02",
            text: "Queued follow-up without a live turn",
          },
        ],
      }),
    });

    const queuedPromptCard = screen
      .getByText("Queued follow-up without a live turn")
      .closest(".pending-prompt-card");
    const pendingPromptQueue = queuedPromptCard?.closest(
      ".conversation-pending-prompts",
    );

    expect(queuedPromptCard).not.toBeNull();
    expect(pendingPromptQueue).not.toBeNull();
    expect(pendingPromptQueue?.closest(".conversation-queued-tail")).not.toBeNull();
    expect(pendingPromptQueue).toContainElement(
      queuedPromptCard as HTMLElement,
    );
    expect(
      within(queuedPromptCard as HTMLElement).getByText("You"),
    ).toBeInTheDocument();
  });

  it("keeps a stable tail while an idle session advances a queued turn", () => {
    renderSessionPanelWithDefaults({
      activeSession: makeSession("session-a", {
        status: "idle",
        messages: [
          {
            id: "message-user",
            type: "text",
            timestamp: "10:00",
            author: "you",
            text: "First prompt",
          },
          {
            id: "message-assistant",
            type: "text",
            timestamp: "10:01",
            author: "assistant",
            text: "First response",
          },
        ],
        pendingPrompts: [
          {
            id: "pending-prompt-a",
            timestamp: "10:02",
            text: "Queued follow-up",
          },
        ],
      }),
    });

    const queuedPromptCard = document.querySelector(".pending-prompt-card");
    const queuedTail = queuedPromptCard?.closest(".conversation-queued-tail");
    expect(queuedTail).toContainElement(queuedPromptCard as HTMLElement);
    expect(queuedTail?.querySelectorAll(".pending-prompt-card")).toHaveLength(1);
    expect(document.querySelector(".activity-card-queue-handoff")).toBeNull();
    expect(screen.getByRole("button", { name: "Cancel queued prompt" })).toBeInTheDocument();
  });

  it.each(["active", "idle"] as const)("offers tracking-only recovery after refused Delete with %s status and no queue", (status) => {
    const onResumeSessionQueue = vi.fn();
    renderSessionPanelWithDefaults({
      activeSession: makeSession("session-a", {
        status, queuePaused: true, sourceTrackingRecovery: true,
        preview: "Session kept: source tracking has not finished.", pendingPrompts: [],
      }),
      onResumeSessionQueue,
    });
    expect(screen.getByText(/Session kept: source tracking has not finished/)).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Recover tracking" }));
    expect(onResumeSessionQueue).toHaveBeenCalledWith("session-a");
    expect(screen.queryByRole("button", { name: "Resume queued prompts" })).not.toBeInTheDocument();
  });

  it.each(["active", "idle"] as const)("hides tracking recovery without the retained-delete marker in %s status", (status) => {
    renderSessionPanelWithDefaults({
      activeSession: makeSession("session-a", {
        status, queuePaused: true, sourceTrackingRecovery: false,
        pendingPrompts: [],
      }),
    });
    expect(screen.queryByRole("button", { name: "Recover tracking" })).not.toBeInTheDocument();
    expect(screen.queryByText("Source tracking recovery")).not.toBeInTheDocument();
  });

  it.each([false, true])("keeps queued work paused during tracking recovery, retained=%s", (retained) => {
    const onResumeSessionQueue = vi.fn();
    renderSessionPanelWithDefaults({
      activeSession: makeSession("session-a", {
        status: "idle", queuePaused: true, sourceTrackingRecovery: true,
        preview: "Session kept: source tracking has not finished.",
        pendingPrompts: [
          { id: "recovery-head", timestamp: "12:00", text: "Original queued work", isEngramRetained: retained, engramInterrupted: retained },
          { id: "recovery-tail", timestamp: "12:01", text: "Queued successor" },
        ],
      }),
      onResumeSessionQueue,
    });
    expect(screen.getByRole("button", { name: "Recover tracking" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Resume queued prompts" })).not.toBeInTheDocument();
    expect(screen.getByText("Original queued work")).toBeInTheDocument();
    expect(screen.getByText("Queued successor")).toBeInTheDocument();
    expect(screen.queryByText("Prompt retained")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Recover tracking" }));
    expect(onResumeSessionQueue).toHaveBeenCalledWith("session-a");
  });

  it.each([false, true])("shows the paused-queue card with a Resume action after Stop, hasNewerHistory=%s", (hasNewerHistory) => {
    const onResumeSessionQueue = vi.fn();
    renderSessionPanelWithDefaults({
      activeSession: makeSession("session-a", {
        status: "idle",
        queuePaused: true,
        preview: "Turn stopped by user.",
        hasNewerHistory,
        messages: [
          {
            id: "message-user",
            type: "text",
            timestamp: "10:00",
            author: "you",
            text: "First prompt",
          },
          {
            id: "message-stopped",
            type: "text",
            timestamp: "10:01",
            author: "assistant",
            text: "Turn stopped by user.",
          },
        ],
        pendingPrompts: [
          {
            id: "pending-prompt-a",
            timestamp: "10:02",
            text: "[TermAl mailbox notification] durable wake",
          },
        ],
      }),
      onResumeSessionQueue,
    });

    const pausedCard = screen
      .getByText("Codex was stopped; the queue is paused")
      .closest(".activity-card-queue-paused");
    expect(pausedCard).not.toBeNull();
    expect(
      screen.getByText("Codex was stopped; the queue is paused"),
    ).toBeInTheDocument();
    expect(screen.getByText(/1 prompt waiting/)).toBeInTheDocument();
    expect(
      screen.queryByText("Codex is starting the next turn"),
    ).not.toBeInTheDocument();
    expect(pausedCard?.querySelector(".activity-spinner")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Resume queued prompts" }));
    expect(onResumeSessionQueue).toHaveBeenCalledWith("session-a");
  });

  it("does not render Engram recovery actions for an ordinary stopped queue prompt", () => {
    renderSessionPanelWithDefaults({
      activeSession: makeSession("session-a", {
        status: "idle",
        queuePaused: true,
        messages: [
          {
            id: "ordinary-stopped-prompt",
            type: "text",
            timestamp: "10:00",
            author: "you",
            text: "Ordinary stopped prompt",
          },
        ],
        pendingPrompts: [
          {
            id: "ordinary-stopped-prompt",
            timestamp: "10:00",
            text: "Ordinary stopped prompt",
          },
        ],
      }),
    });

    expect(screen.queryByText("Prompt retained")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Cancel retained prompt" }),
    ).not.toBeInTheDocument();
  });

  it("labels a queued peer prompt with its sender session name", () => {
    renderSessionPanelWithDefaults({
      activeSession: makeSession("session-a", {
        messages: [],
        pendingPrompts: [
          {
            id: "pending-peer-prompt",
            timestamp: "10:03",
            text: "Message waiting from another session",
            source: {
              sessionId: "session-1743",
              name: "Comovo",
            },
          },
        ],
      }),
    });

    const queuedPromptCard = screen
      .getByText("Message waiting from another session")
      .closest(".pending-prompt-card") as HTMLElement;

    expect(within(queuedPromptCard).getByText("Comovo")).toBeInTheDocument();
    expect(within(queuedPromptCard).queryByText("You")).not.toBeInTheDocument();
  });

  it("renders queued mailbox wakeups as compact launch cards without changing queue controls", () => {
    const onCancelQueuedPrompt = vi.fn();
    const onOpenMailbox = vi.fn();
    const activationText = [
      "[TermAl mailbox notification]",
      "Mailbox `mailbox-queued` has 2 unread message(s). Latest inbound: #7 from Termal::Fable.",
      "First use `termal_list_mailboxes`, then `termal_read_mailbox`, then `termal_acknowledge_mailbox`.",
    ].join("\n");

    renderSessionPanelWithDefaults({
      activeSession: makeSession("session-a", {
        messages: [],
        pendingPrompts: [
          {
            id: "pending-mailbox-wakeup",
            timestamp: "10:04",
            text: activationText,
            source: {
              kind: "mailbox",
              sessionId: "session-fable",
              name: "Termal::Fable",
              mailbox: {
                mailboxId: "mailbox-queued",
                messageId: "mailbox-message-7",
                sequence: 7,
                unreadCount: 2,
              },
            },
          },
        ],
      }),
      onCancelQueuedPrompt,
      onOpenMailbox,
    });

    expect(
      screen.queryByText(/termal_list_mailboxes/i),
    ).not.toBeInTheDocument();
    expect(screen.getByText("Mailbox notification #7")).toBeInTheDocument();
    expect(screen.getAllByText("Termal::Fable").length).toBeGreaterThan(0);
    expect(screen.getByText("2 unread")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Open mailbox →" }));
    expect(onOpenMailbox).toHaveBeenCalledWith("mailbox-queued");

    fireEvent.click(
      screen.getByRole("button", { name: "Cancel queued prompt" }),
    );
    expect(onCancelQueuedPrompt).toHaveBeenCalledWith(
      "session-a",
      "pending-mailbox-wakeup",
    );
  });

  it("collapses a long queued peer prompt inside the live tail", () => {
    const finalFinding = "Queued peer report final finding.";
    const peerText = [
      "Greg asked me to send you this review.",
      "",
      "Detailed queued finding. ".repeat(40),
      finalFinding,
    ].join("\n");

    renderSessionPanelWithDefaults({
      activeSession: makeSession("session-a", {
        messages: [],
        pendingPrompts: [
          {
            id: "pending-long-peer-prompt",
            timestamp: "10:04",
            text: peerText,
            source: {
              sessionId: "session-investor",
              name: "Investor",
            },
          },
        ],
      }),
    });

    const queuedPromptCard = screen
      .getByText("Greg asked me to send you this review.")
      .closest(".pending-prompt-card") as HTMLElement;

    expect(within(queuedPromptCard).getByText("Investor")).toBeInTheDocument();
    expect(
      within(queuedPromptCard).queryByText(finalFinding),
    ).not.toBeInTheDocument();

    fireEvent.click(
      within(queuedPromptCard).getByRole("button", {
        name: "Show full message",
      }),
    );

    expect(
      queuedPromptCard.querySelector(".expandable-session-message"),
    ).toHaveClass("is-expanded");
    expect(
      queuedPromptCard.querySelector(".long-peer-message-copy"),
    ).toHaveTextContent(finalFinding);
  });

  it("labels and collapses a mixed-sender queued peer batch", () => {
    const finalFinding = "The second queued peer finding.";
    const peerBatchText = [
      "[TermAl cross-session message batch]",
      "2 pending messages, FIFO, newest last.",
      "Detailed queued batch message. ".repeat(30),
      finalFinding,
    ].join("\n");

    renderSessionPanelWithDefaults({
      activeSession: makeSession("session-a", {
        messages: [],
        pendingPrompts: [
          {
            id: "pending-peer-batch",
            timestamp: "10:05",
            text: peerBatchText,
            source: { kind: "peerBatch", name: "Peer queue" },
          },
        ],
      }),
    });

    const queuedPromptCard = screen
      .getByText("[TermAl cross-session message batch]")
      .closest(".pending-prompt-card") as HTMLElement;

    expect(
      within(queuedPromptCard).getByText("Peer queue"),
    ).toBeInTheDocument();
    expect(
      within(queuedPromptCard).queryByText(finalFinding),
    ).not.toBeInTheDocument();
    expect(
      within(queuedPromptCard).getByRole("button", {
        name: "Show full message",
      }),
    ).toBeInTheDocument();
  });

  it("labels and collapses a queued delegation result prompt", () => {
    const fanInText = [
      "Codex + Claude /review-code fan-in",
      "",
      "Wait id: `delegation-wait-1234`",
      "Mode: `all`",
      "Parent session: `session-630`",
      "",
      "Delegations:",
      "- `delegation-codex`: completed - Codex /review-code",
      "- `delegation-claude`: completed - Claude /review-code",
      "",
      "Results:",
      "### Codex /review-code",
      "No findings.",
    ].join("\n");

    renderSessionPanelWithDefaults({
      activeSession: makeSession("session-a", {
        messages: [],
        pendingPrompts: [
          {
            id: "pending-delegation-fan-in",
            timestamp: "10:04",
            text: fanInText,
          },
        ],
      }),
    });

    const queuedPromptCard = screen
      .getByText("Codex + Claude /review-code fan-in", { exact: false })
      .closest(".pending-prompt-card") as HTMLElement;

    expect(within(queuedPromptCard).getByText("Fan-in")).toBeInTheDocument();
    expect(within(queuedPromptCard).queryByText("You")).not.toBeInTheDocument();
    expect(
      within(queuedPromptCard).queryByText("No findings."),
    ).not.toBeInTheDocument();

    fireEvent.click(
      within(queuedPromptCard).getByRole("button", {
        name: "Show delegation results",
      }),
    );

    expect(
      queuedPromptCard.querySelector(".delegation-fan-in-message"),
    ).toHaveClass("is-expanded");
    expect(
      queuedPromptCard.querySelector(".delegation-fan-in-results"),
    ).not.toBeNull();
    expect(
      queuedPromptCard.querySelector(".prompt-expansion-copy"),
    ).toHaveTextContent("No findings.");
  });

  it("allows canceling a local-only optimistic pending prompt", () => {
    const onCancelQueuedPrompt = vi.fn();
    renderSessionPanelWithDefaults({
      activeSession: makeSession("session-a", {
        messages: [],
        pendingPrompts: [
          {
            id: "optimistic-send-session-a-abc-1",
            timestamp: "10:02",
            text: "Optimistic follow-up",
            localOnly: true,
          },
        ],
      }),
      onCancelQueuedPrompt,
    });

    expect(screen.getByText("Optimistic follow-up")).toBeInTheDocument();
    fireEvent.click(
      screen.getByRole("button", { name: "Cancel queued prompt" }),
    );
    expect(onCancelQueuedPrompt).toHaveBeenCalledWith(
      "session-a",
      "optimistic-send-session-a-abc-1",
    );
  });

  it("does not attach a native tooltip to queued prompt cancel buttons", () => {
    renderSessionPanelWithDefaults({
      activeSession: makeSession("session-a", {
        messages: [],
        pendingPrompts: [
          {
            id: "pending-prompt-a",
            timestamp: "10:02",
            text: "Queued follow-up",
          },
        ],
      }),
    });

    expect(
      screen.getByRole("button", { name: "Cancel queued prompt" }),
    ).not.toHaveAttribute("title");
  });

  it("keeps the queued tail mounted when explicit turn state becomes idle", async () => {
    vi.useFakeTimers();
    const activeSession = makeSession("session-a", {
      status: "active",
      messages: [
        {
          id: "message-user",
          type: "text",
          timestamp: "10:00",
          author: "you",
          text: "Current prompt",
        },
      ],
      pendingPrompts: [
        {
          id: "pending-prompt-a",
          timestamp: "10:02",
          text: "Queued follow-up after current turn",
        },
      ],
    });
    const renderPanel = createAgentSessionPanelHarness({
      activeSession,
    });
    const { rerender } = render(renderPanel({ liveTailPinned: true }));

    const liveTail = document.querySelector(".conversation-queued-tail");
    const queuedPromptCard = screen
      .getByText("Queued follow-up after current turn")
      .closest(".pending-prompt-card");
    expect(liveTail).not.toBeNull();
    expect(liveTail).toContainElement(queuedPromptCard as HTMLElement);

    await act(async () => {
      await vi.advanceTimersToNextTimerAsync();
    });

    act(() => {
      syncComposerSessionsStore({
        sessions: [{ ...activeSession, status: "idle" }],
        draftsBySessionId: {}, draftAttachmentsBySessionId: {},
      });
    });
    rerender(renderPanel());

    expect(screen.queryByText("Live turn")).not.toBeInTheDocument();
    expect(
      screen
        .getByText("Queued follow-up after current turn")
        .closest(".pending-prompt-card"),
    ).toBe(queuedPromptCard);
    expect(liveTail).toBeInTheDocument();
    expect(
      screen.getByText("Queued follow-up after current turn"),
    ).toBeInTheDocument();
    expect(
      screen
        .getByText("Queued follow-up after current turn")
        .closest(".conversation-queued-tail"),
    ).toBe(liveTail);
  });

  describe("ordinary queue pause cause", () => {
    function renderPausedQueue(preview: string) {
      renderSessionPanelWithDefaults({
        activeSession: makeSession("session-paused", {
          status: "idle", queuePaused: true, preview,
          pendingPrompts: [{ id: "paused-head", timestamp: "10:00", text: "Paused head prompt" }],
        }),
        onResumeSessionQueue: vi.fn(), onCancelQueuedPrompt: vi.fn(),
      });
    }

    it("keeps a real Stop actionable without an Engram retry owner", () => {
      renderPausedQueue("Turn stopped by user.");
      expect(screen.getByText("Codex was stopped; the queue is paused")).toBeInTheDocument();
      expect(screen.getByRole("button", { name: "Resume queued prompts" })).toBeEnabled();
      expect(screen.getByText("Paused head prompt")).toBeInTheDocument();
    });

    it("keeps an ordinary provider failure visible", () => {
      const preview = "Codex reported an error: the provider is overloaded.";
      renderPausedQueue(preview);
      expect(screen.getByText("The queue is paused")).toBeInTheDocument();
      expect(screen.getByText(preview)).toBeInTheDocument();
      expect(screen.getByRole("button", { name: "Resume queued prompts" })).toBeEnabled();
    });

    it("shows old retry prose only as text, without promising an automatic retry", () => {
      const preview = "Engram: Waiting/Unknown. Original prompt retained; resume to retry or cancel.";
      renderPausedQueue(preview);
      expect(screen.getByText("The queue is paused")).toBeInTheDocument();
      expect(screen.getByText(preview)).toBeInTheDocument();
      expect(screen.queryByText("Retrying automatically; no action is needed")).not.toBeInTheDocument();
      expect(screen.getByText("1 prompt waiting. Send a new prompt or resume the queue to continue.")).toBeInTheDocument();
    });
  });
});
