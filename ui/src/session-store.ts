// Narrow frontend session store used by incremental responsiveness refactors.
//
// What this file owns:
//   - A small `useSyncExternalStore`-backed store for session slices that need
//     stronger identity guarantees than broad prop-threading currently offers.
//   - The first migrated slices:
//       * `ComposerSessionSnapshot` for the prompt composer/footer path
//       * `SessionSummarySnapshot` for pane/tab surfaces that do not need
//         transcript-bearing session objects
//   - Structural-sharing sync helpers so unchanged slices preserve object/array
//     identity even when the broader `sessions[]` tree updates.
//
// What this file does NOT own:
//   - The authoritative application state. `App.tsx` still owns the source
//     state and bridges selected slices into this store.
//   - Live transport / revision semantics. `app-live-state.ts` remains the
//     source of truth for snapshot and delta adoption.
//   - Full session rendering or transcript data. This store is intentionally
//     narrow and exists to decouple the prompt path first.

import { useMemo, useSyncExternalStore } from "react";
import {
  recordSessionStreamingTextState,
  resetSessionStreamingTextStateForTesting,
} from "./session-streaming-text";
import type {
  AgentType,
  ApprovalPolicy,
  ClaudeApprovalMode,
  ClaudeEffortLevel,
  CodexReasoningEffort,
  CursorMode,
  GeminiApprovalMode,
  GeminiReasoning,
  Message,
  Session,
  SessionModelOption,
} from "./types";
import type { DraftImageAttachment } from "./app-utils";
import { sameGeminiReasoning } from "./session-reconcile";

export type ComposerDraftAttachment = Readonly<{
  byteSize: number;
  fileName: string;
  id: string;
  mediaType: string;
  previewUrl: string;
}>;

export type ComposerSessionSnapshot = Readonly<{
  status: Session["status"];
  remoteId?: Session["remoteId"];
  opencodeApprovalMode?: Session["opencodeApprovalMode"];
  approvalPolicy?: ApprovalPolicy | null;
  agent: AgentType;
  agentCommandsRevision?: number;
  claudeApprovalMode?: ClaudeApprovalMode | null;
  claudeEffort?: ClaudeEffortLevel | null;
  codexFastMode?: boolean;
  committedDraft: string;
  cursorMode?: CursorMode | null;
  draftAttachments: readonly ComposerDraftAttachment[];
  geminiApprovalMode?: GeminiApprovalMode | null;
  geminiReasoning?: GeminiReasoning;
  opencodeModel?: string | null;
  opencodeEffort?: string | null;
  opencodeCurrentEffort?: string | null;
  opencodeEffortOptions?: readonly SessionModelOption[];
  kimiApprovalMode?: Session["kimiApprovalMode"];
  kimiMode?: Session["kimiMode"];
  kimiCurrentMode?: Session["kimiCurrentMode"];
  kimiEffort?: string | null;
  kimiCurrentEffort?: string | null;
  kimiEffortOptions?: readonly SessionModelOption[];
  opencodeMode?: string | null;
  opencodeCurrentMode?: string | null;
  opencodeModeOptions?: readonly SessionModelOption[];
  id: string;
  model: string;
  modelOptions?: readonly SessionModelOption[];
  name: string;
  promptHistory: readonly string[];
  reasoningEffort?: CodexReasoningEffort | null;
  sandboxMode?: Session["sandboxMode"];
  workdir: string;
}>;

export type SessionSummarySnapshot = Readonly<{
  opencodeApprovalMode?: Session["opencodeApprovalMode"];
  approvalPolicy?: ApprovalPolicy | null;
  agent: AgentType;
  agentCommandsRevision?: number;
  claudeApprovalMode?: ClaudeApprovalMode | null;
  claudeEffort?: ClaudeEffortLevel | null;
  codexThreadState?: Session["codexThreadState"];
  codexFastMode?: boolean;
  cursorMode?: CursorMode | null;
  externalSessionId?: string | null;
  geminiApprovalMode?: GeminiApprovalMode | null;
  geminiReasoning?: GeminiReasoning;
  opencodeModel?: string | null;
  opencodeEffort?: string | null;
  opencodeCurrentEffort?: string | null;
  opencodeEffortOptions?: readonly SessionModelOption[];
  kimiApprovalMode?: Session["kimiApprovalMode"];
  kimiMode?: Session["kimiMode"];
  kimiCurrentMode?: Session["kimiCurrentMode"];
  kimiEffort?: string | null;
  kimiCurrentEffort?: string | null;
  kimiEffortOptions?: readonly SessionModelOption[];
  opencodeMode?: string | null;
  opencodeCurrentMode?: string | null;
  opencodeModeOptions?: readonly SessionModelOption[];
  id: string;
  lastResponseTimestamp?: string | null;
  model: string;
  modelOptions?: readonly SessionModelOption[];
  name: string;
  role?: string | null;
  projectId?: string | null;
  // Mirrors Session.remoteId: non-empty when present; absent for local sessions.
  remoteId?: string;
  reasoningEffort?: CodexReasoningEffort | null;
  sandboxMode?: Session["sandboxMode"];
  status: Session["status"];
  workdir: string;
}>;

type SessionStoreState = Readonly<{
  composerSessionsById: Readonly<Record<string, ComposerSessionSnapshot>>;
  sessionRecordsById: Readonly<Record<string, Session>>;
  sessionSummariesById: Readonly<Record<string, SessionSummarySnapshot>>;
}>;

type SyncComposerSessionsParams = Readonly<{
  draftAttachmentsBySessionId: Readonly<Record<string, DraftImageAttachment[]>>;
  draftsBySessionId: Readonly<Record<string, string>>;
  sessions: readonly Session[];
}>;

type SyncComposerSessionsStoreIncrementalParams = Readonly<{
  changedSessions: readonly Session[];
  draftAttachmentsBySessionId: Readonly<Record<string, DraftImageAttachment[]>>;
  draftsBySessionId: Readonly<Record<string, string>>;
  removedSessionIds?: readonly string[];
}>;

type SyncComposerDraftForSessionParams = Readonly<{
  draftAttachments: readonly DraftImageAttachment[];
  committedDraft: string;
  sessionId: string;
}>;

type UpsertSessionStoreSessionParams = Readonly<{
  draftAttachments: readonly DraftImageAttachment[];
  committedDraft: string;
  session: Session;
}>;

type RemoveSessionFromStoreParams = Readonly<{
  sessionId: string;
}>;

const EMPTY_PROMPT_HISTORY: readonly string[] = [];
const PROMPT_HISTORY_LIMIT = 64;
const EMPTY_DRAFT_ATTACHMENTS: readonly ComposerDraftAttachment[] = [];
const EMPTY_COMPOSER_SESSIONS_BY_ID: Readonly<Record<string, ComposerSessionSnapshot>> = {};
const EMPTY_SESSION_RECORDS_BY_ID: Readonly<Record<string, Session>> = {};
const EMPTY_SESSION_SUMMARIES_BY_ID: Readonly<Record<string, SessionSummarySnapshot>> = {};
const INITIAL_STATE: SessionStoreState = {
  composerSessionsById: EMPTY_COMPOSER_SESSIONS_BY_ID,
  sessionRecordsById: EMPTY_SESSION_RECORDS_BY_ID,
  sessionSummariesById: EMPTY_SESSION_SUMMARIES_BY_ID,
};

let currentState: SessionStoreState = INITIAL_STATE;
const listeners = new Set<() => void>();

function emitStoreChange() {
  listeners.forEach((listener) => listener());
}

function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

function getSessionSummariesByIdSnapshot() {
  return currentState.sessionSummariesById;
}

function makeSessionSummarySnapshotGetter(sessionId: string | null) {
  return () =>
    sessionId ? currentState.sessionSummariesById[sessionId] ?? null : null;
}

function makeSessionRecordSnapshotGetter(sessionId: string | null) {
  return () =>
    sessionId ? currentState.sessionRecordsById[sessionId] ?? null : null;
}

function makeComposerSessionSnapshotGetter(sessionId: string | null) {
  return () =>
    sessionId ? currentState.composerSessionsById[sessionId] ?? null : null;
}

function uniqueSessionSummaryIds(sessionIds: readonly string[]) {
  const seen = new Set<string>();
  const uniqueIds: string[] = [];
  sessionIds.forEach((sessionId) => {
    if (!sessionId || seen.has(sessionId)) {
      return;
    }
    seen.add(sessionId);
    uniqueIds.push(sessionId);
  });
  return uniqueIds;
}

function selectedSessionSummariesAreSame(
  previous: Readonly<Record<string, SessionSummarySnapshot>>,
  sessionIds: readonly string[],
) {
  let nextCount = 0;
  for (const sessionId of sessionIds) {
    const nextSummary = currentState.sessionSummariesById[sessionId];
    if (!nextSummary) {
      if (previous[sessionId] !== undefined) {
        return false;
      }
      continue;
    }
    nextCount += 1;
    if (previous[sessionId] !== nextSummary) {
      return false;
    }
  }
  return Object.keys(previous).length === nextCount;
}

function buildSelectedSessionSummaries(sessionIds: readonly string[]) {
  let nextSummaries: Record<string, SessionSummarySnapshot> | null = null;
  sessionIds.forEach((sessionId) => {
    const summary = currentState.sessionSummariesById[sessionId];
    if (!summary) {
      return;
    }
    nextSummaries ??= {};
    nextSummaries[sessionId] = summary;
  });
  return nextSummaries ?? EMPTY_SESSION_SUMMARIES_BY_ID;
}

function makeSessionSummarySelectionGetter(sessionIds: readonly string[]) {
  const selectedSessionIds = uniqueSessionSummaryIds(sessionIds);
  let previousSnapshot: Readonly<Record<string, SessionSummarySnapshot>> =
    EMPTY_SESSION_SUMMARIES_BY_ID;

  return () => {
    if (selectedSessionIds.length === 0) {
      previousSnapshot = EMPTY_SESSION_SUMMARIES_BY_ID;
      return previousSnapshot;
    }
    if (selectedSessionSummariesAreSame(previousSnapshot, selectedSessionIds)) {
      return previousSnapshot;
    }
    previousSnapshot = buildSelectedSessionSummaries(selectedSessionIds);
    return previousSnapshot;
  };
}

function sameStringArray(
  previous: readonly string[] | undefined,
  next: readonly string[] | undefined,
) {
  if (previous === next) {
    return true;
  }
  if ((previous?.length ?? 0) !== (next?.length ?? 0)) {
    return false;
  }
  for (let index = 0; index < (previous?.length ?? 0); index += 1) {
    if (previous?.[index] !== next?.[index]) {
      return false;
    }
  }
  return true;
}

function sameSessionModelOptions(
  previous: readonly SessionModelOption[] | undefined,
  next: readonly SessionModelOption[] | undefined,
) {
  if (previous === next) {
    return true;
  }
  if ((previous?.length ?? 0) !== (next?.length ?? 0)) {
    return false;
  }
  for (let index = 0; index < (previous?.length ?? 0); index += 1) {
    const previousOption = previous?.[index];
    const nextOption = next?.[index];
    if (!previousOption || !nextOption) {
      return false;
    }
    if (
      previousOption.label !== nextOption.label ||
      previousOption.value !== nextOption.value ||
      previousOption.description !== nextOption.description ||
      !sameStringArray(previousOption.badges, nextOption.badges) ||
      !sameStringArray(
        previousOption.supportedClaudeEffortLevels,
        nextOption.supportedClaudeEffortLevels,
      ) ||
      !sameStringArray(
        previousOption.supportedReasoningEfforts,
        nextOption.supportedReasoningEfforts,
      ) ||
      !sameSessionModelServiceTiers(
        previousOption.serviceTiers,
        nextOption.serviceTiers,
      ) ||
      previousOption.defaultReasoningEffort !== nextOption.defaultReasoningEffort
    ) {
      return false;
    }
  }
  return true;
}

function sameSessionModelServiceTiers(
  previous: SessionModelOption["serviceTiers"],
  next: SessionModelOption["serviceTiers"],
) {
  if (previous === next) {
    return true;
  }
  if ((previous?.length ?? 0) !== (next?.length ?? 0)) {
    return false;
  }
  return (previous ?? []).every((tier, index) => {
    const nextTier = next?.[index];
    return (
      nextTier?.id === tier.id &&
      nextTier.label === tier.label &&
      nextTier.description === tier.description
    );
  });
}

function collectUserPromptHistory(messages: readonly Message[]) {
  const prompts = messages.flatMap((message) => {
    if (message.type !== "text" || message.author !== "you") {
      return [];
    }

    const prompt = message.text.trim();
    return prompt ? [prompt] : [];
  });
  const boundedPrompts = prompts.slice(-PROMPT_HISTORY_LIMIT);
  return boundedPrompts.length === 0 ? EMPTY_PROMPT_HISTORY : boundedPrompts;
}

function mergeProjectedPromptHistoryWithResidentMessages(
  projected: readonly string[],
  messages: readonly Message[],
) {
  const resident = collectUserPromptHistory(messages);
  if (resident.length === 0) {
    return projected.length === 0
      ? EMPTY_PROMPT_HISTORY
      : projected.slice(-PROMPT_HISTORY_LIMIT);
  }

  // The resident transcript is a suffix window. Find its longest overlap with
  // the projected history, then append only prompts that arrived after the
  // projection was requested. This preserves duplicate prompts and prevents a
  // stale targeted response from dropping a just-submitted local prompt.
  const maxOverlap = Math.min(projected.length, resident.length);
  let overlap = maxOverlap;
  while (overlap > 0) {
    let matches = true;
    for (let index = 0; index < overlap; index += 1) {
      if (projected[projected.length - overlap + index] !== resident[index]) {
        matches = false;
        break;
      }
    }
    if (matches) {
      break;
    }
    overlap -= 1;
  }

  const merged = [...projected, ...resident.slice(overlap)].slice(
    -PROMPT_HISTORY_LIMIT,
  );
  return merged.length === 0 ? EMPTY_PROMPT_HISTORY : merged;
}

function collectLastResponseTimestamp(messages: readonly Message[]) {
  for (let index = messages.length - 1; index >= 0; index -= 1) {
    const message = messages[index];
    if (message.author !== "assistant") {
      continue;
    }

    const timestamp = message.timestamp.trim();
    if (timestamp) {
      return timestamp;
    }
  }

  return null;
}

function sameDraftAttachments(
  previous: readonly ComposerDraftAttachment[] | undefined,
  next: readonly ComposerDraftAttachment[] | undefined,
) {
  if (previous === next) {
    return true;
  }
  if ((previous?.length ?? 0) !== (next?.length ?? 0)) {
    return false;
  }
  for (let index = 0; index < (previous?.length ?? 0); index += 1) {
    const previousAttachment = previous?.[index];
    const nextAttachment = next?.[index];
    if (!previousAttachment || !nextAttachment) {
      return false;
    }
    if (
      previousAttachment.id !== nextAttachment.id ||
      previousAttachment.fileName !== nextAttachment.fileName ||
      previousAttachment.mediaType !== nextAttachment.mediaType ||
      previousAttachment.byteSize !== nextAttachment.byteSize ||
      previousAttachment.previewUrl !== nextAttachment.previewUrl
    ) {
      return false;
    }
  }
  return true;
}

function buildDraftAttachmentsSnapshot(
  draftAttachments: readonly DraftImageAttachment[],
  previous: readonly ComposerDraftAttachment[] | undefined,
) {
  if (draftAttachments.length === 0) {
    return previous?.length ? EMPTY_DRAFT_ATTACHMENTS : (previous ?? EMPTY_DRAFT_ATTACHMENTS);
  }

  const nextAttachments = draftAttachments.map((attachment) => ({
    byteSize: attachment.byteSize,
    fileName: attachment.fileName,
    id: attachment.id,
    mediaType: attachment.mediaType,
    previewUrl: attachment.previewUrl,
  }));

  return sameDraftAttachments(previous, nextAttachments) ? (previous ?? nextAttachments) : nextAttachments;
}

function buildComposerSessionSnapshot(
  session: Session,
  committedDraft: string,
  draftAttachments: readonly DraftImageAttachment[],
  previousSession: Session | undefined,
  previous: ComposerSessionSnapshot | undefined,
) {
  const nextPromptHistory = resolvePromptHistory(
    session,
    previousSession,
    previous,
  );
  const promptHistory =
    previous && sameStringArray(previous.promptHistory, nextPromptHistory)
      ? previous.promptHistory
      : nextPromptHistory;
  const nextModelOptions =
    previous && sameSessionModelOptions(previous.modelOptions, session.modelOptions)
      ? previous.modelOptions
      : session.modelOptions;
  const nextOpenCodeModeOptions =
    previous &&
    sameSessionModelOptions(previous.opencodeModeOptions, session.opencodeModeOptions)
      ? previous.opencodeModeOptions
      : session.opencodeModeOptions;
  const nextKimiEffortOptions =
    previous && sameSessionModelOptions(previous.kimiEffortOptions, session.kimiEffortOptions)
      ? previous.kimiEffortOptions
      : session.kimiEffortOptions;
  const nextOpenCodeEffortOptions =
    previous &&
    sameSessionModelOptions(previous.opencodeEffortOptions, session.opencodeEffortOptions)
      ? previous.opencodeEffortOptions
      : session.opencodeEffortOptions;
  const nextDraftAttachments = buildDraftAttachmentsSnapshot(
    draftAttachments,
    previous?.draftAttachments,
  );

  if (
    previous &&
    previous.id === session.id &&
    previous.name === session.name &&
    previous.remoteId === session.remoteId &&
    previous.agent === session.agent &&
    previous.workdir === session.workdir &&
    previous.model === session.model &&
    previous.modelOptions === nextModelOptions &&
    previous.approvalPolicy === session.approvalPolicy &&
    previous.claudeEffort === session.claudeEffort &&
    previous.reasoningEffort === session.reasoningEffort &&
    previous.codexFastMode === session.codexFastMode &&
    previous.sandboxMode === session.sandboxMode &&
    previous.cursorMode === session.cursorMode &&
    previous.claudeApprovalMode === session.claudeApprovalMode &&
    previous.geminiApprovalMode === session.geminiApprovalMode &&
    sameGeminiReasoning(previous.geminiReasoning, session.geminiReasoning) &&
    previous.opencodeModel === session.opencodeModel &&
    previous.opencodeApprovalMode === session.opencodeApprovalMode &&
    previous.opencodeEffort === session.opencodeEffort &&
    previous.kimiApprovalMode === session.kimiApprovalMode &&
    previous.kimiMode === session.kimiMode &&
    previous.kimiCurrentMode === session.kimiCurrentMode &&
    previous.kimiEffort === session.kimiEffort &&
    previous.kimiCurrentEffort === session.kimiCurrentEffort &&
    previous.kimiEffortOptions === nextKimiEffortOptions &&
    previous.opencodeCurrentEffort === session.opencodeCurrentEffort &&
    previous.opencodeEffortOptions === nextOpenCodeEffortOptions &&
    previous.opencodeMode === session.opencodeMode &&
    previous.opencodeCurrentMode === session.opencodeCurrentMode &&
    previous.opencodeModeOptions === nextOpenCodeModeOptions &&
    previous.agentCommandsRevision === session.agentCommandsRevision &&
    previous.committedDraft === committedDraft &&
    previous.draftAttachments === nextDraftAttachments &&
    previous.promptHistory === promptHistory &&
    previous.status === session.status
  ) {
    return previous;
  }

  return {
    approvalPolicy: session.approvalPolicy,
    agent: session.agent,
    agentCommandsRevision: session.agentCommandsRevision,
    claudeApprovalMode: session.claudeApprovalMode,
    claudeEffort: session.claudeEffort,
    codexFastMode: session.codexFastMode,
    committedDraft,
    cursorMode: session.cursorMode,
    draftAttachments: nextDraftAttachments,
    geminiApprovalMode: session.geminiApprovalMode,
    geminiReasoning: session.geminiReasoning,
    opencodeModel: session.opencodeModel,
    opencodeApprovalMode: session.opencodeApprovalMode,
    opencodeEffort: session.opencodeEffort,
    kimiApprovalMode: session.kimiApprovalMode,
    kimiMode: session.kimiMode,
    kimiCurrentMode: session.kimiCurrentMode,
    kimiEffort: session.kimiEffort,
    kimiCurrentEffort: session.kimiCurrentEffort,
    kimiEffortOptions: nextKimiEffortOptions,
    opencodeCurrentEffort: session.opencodeCurrentEffort,
    opencodeEffortOptions: nextOpenCodeEffortOptions,
    opencodeMode: session.opencodeMode,
    opencodeCurrentMode: session.opencodeCurrentMode,
    opencodeModeOptions: nextOpenCodeModeOptions,
    id: session.id,
    model: session.model,
    modelOptions: nextModelOptions,
    name: session.name,
    remoteId: session.remoteId,
    promptHistory,
    status: session.status,
    reasoningEffort: session.reasoningEffort,
    sandboxMode: session.sandboxMode,
    workdir: session.workdir,
  };
}

function resolvePromptHistory(
  session: Session,
  previousSession: Session | undefined,
  previousSnapshot: ComposerSessionSnapshot | undefined,
) {
  const projectedPromptHistory = session.promptHistory;
  const hasProjectedPromptHistory = projectedPromptHistory !== undefined;
  if (
    projectedPromptHistory !== undefined &&
    projectedPromptHistory !== previousSession?.promptHistory
  ) {
    return mergeProjectedPromptHistoryWithResidentMessages(
      projectedPromptHistory,
      session.messages,
    );
  }
  if (!previousSnapshot) {
    return session.promptHistory ?? collectUserPromptHistory(session.messages);
  }
  if (!previousSession) {
    return session.promptHistory ?? collectUserPromptHistory(session.messages);
  }
  if (previousSession.messages === session.messages) {
    return previousSnapshot.promptHistory;
  }

  const previousMessages = previousSession.messages;
  const nextMessages = session.messages;
  const previousLength = previousMessages.length;
  const nextLength = nextMessages.length;

  if (nextLength < previousLength) {
    return hasProjectedPromptHistory
      ? previousSnapshot.promptHistory
      : collectUserPromptHistory(nextMessages);
  }

  const previousLastMessage =
    previousLength > 0 ? previousMessages[previousLength - 1] : null;
  const nextPreviousBoundaryMessage =
    previousLength > 0 ? nextMessages[previousLength - 1] : null;
  if (
    previousLastMessage &&
    nextPreviousBoundaryMessage?.id !== previousLastMessage.id
  ) {
    return hasProjectedPromptHistory
      ? previousSnapshot.promptHistory
      : collectUserPromptHistory(nextMessages);
  }

  if (nextLength === previousLength) {
    const nextLastMessage = nextMessages[nextLength - 1];
    if (
      nextLastMessage &&
      nextLastMessage.id === previousLastMessage?.id &&
      nextLastMessage.type === "text" &&
      nextLastMessage.author !== "you"
    ) {
      return previousSnapshot.promptHistory;
    }

    return hasProjectedPromptHistory
      ? previousSnapshot.promptHistory
      : collectUserPromptHistory(nextMessages);
  }

  const appendedMessages = nextMessages.slice(previousLength);
  if (
    appendedMessages.length > 0 &&
    appendedMessages.every(
      (message) => message.type !== "text" || message.author !== "you",
    )
  ) {
    return previousSnapshot.promptHistory;
  }

  if (hasProjectedPromptHistory) {
    const appendedPrompts = collectUserPromptHistory(appendedMessages);
    if (appendedPrompts.length === 0) {
      return previousSnapshot.promptHistory;
    }
    return [...previousSnapshot.promptHistory, ...appendedPrompts].slice(
      -PROMPT_HISTORY_LIMIT,
    );
  }

  return collectUserPromptHistory(nextMessages);
}

function buildSessionSummarySnapshot(
  session: Session,
  previous: SessionSummarySnapshot | undefined,
) {
  const lastResponseTimestamp = collectLastResponseTimestamp(session.messages);
  const nextModelOptions =
    previous && sameSessionModelOptions(previous.modelOptions, session.modelOptions)
      ? previous.modelOptions
      : session.modelOptions;
  const nextOpenCodeModeOptions =
    previous &&
    sameSessionModelOptions(previous.opencodeModeOptions, session.opencodeModeOptions)
      ? previous.opencodeModeOptions
      : session.opencodeModeOptions;
  const nextKimiEffortOptions =
    previous && sameSessionModelOptions(previous.kimiEffortOptions, session.kimiEffortOptions)
      ? previous.kimiEffortOptions
      : session.kimiEffortOptions;
  const nextOpenCodeEffortOptions =
    previous &&
    sameSessionModelOptions(previous.opencodeEffortOptions, session.opencodeEffortOptions)
      ? previous.opencodeEffortOptions
      : session.opencodeEffortOptions;

  if (
    previous &&
    previous.id === session.id &&
    previous.name === session.name &&
    (previous.role ?? null) === (session.role ?? null) &&
    previous.agent === session.agent &&
    previous.workdir === session.workdir &&
    previous.projectId === session.projectId &&
    previous.remoteId === session.remoteId &&
    previous.status === session.status &&
    previous.model === session.model &&
    previous.modelOptions === nextModelOptions &&
    previous.approvalPolicy === session.approvalPolicy &&
    previous.claudeEffort === session.claudeEffort &&
    previous.reasoningEffort === session.reasoningEffort &&
    previous.codexFastMode === session.codexFastMode &&
    previous.sandboxMode === session.sandboxMode &&
    previous.cursorMode === session.cursorMode &&
    previous.claudeApprovalMode === session.claudeApprovalMode &&
    previous.geminiApprovalMode === session.geminiApprovalMode &&
    sameGeminiReasoning(previous.geminiReasoning, session.geminiReasoning) &&
    previous.opencodeModel === session.opencodeModel &&
    previous.opencodeApprovalMode === session.opencodeApprovalMode &&
    previous.opencodeEffort === session.opencodeEffort &&
    previous.kimiApprovalMode === session.kimiApprovalMode &&
    previous.kimiMode === session.kimiMode &&
    previous.kimiCurrentMode === session.kimiCurrentMode &&
    previous.kimiEffort === session.kimiEffort &&
    previous.kimiCurrentEffort === session.kimiCurrentEffort &&
    previous.kimiEffortOptions === nextKimiEffortOptions &&
    previous.opencodeCurrentEffort === session.opencodeCurrentEffort &&
    previous.opencodeEffortOptions === nextOpenCodeEffortOptions &&
    previous.opencodeMode === session.opencodeMode &&
    previous.opencodeCurrentMode === session.opencodeCurrentMode &&
    previous.opencodeModeOptions === nextOpenCodeModeOptions &&
    previous.externalSessionId === session.externalSessionId &&
    previous.agentCommandsRevision === session.agentCommandsRevision &&
    previous.codexThreadState === session.codexThreadState &&
    previous.lastResponseTimestamp === lastResponseTimestamp
  ) {
    return previous;
  }

  return {
    approvalPolicy: session.approvalPolicy,
    agent: session.agent,
    agentCommandsRevision: session.agentCommandsRevision,
    claudeApprovalMode: session.claudeApprovalMode,
    claudeEffort: session.claudeEffort,
    codexThreadState: session.codexThreadState,
    codexFastMode: session.codexFastMode,
    cursorMode: session.cursorMode,
    externalSessionId: session.externalSessionId,
    geminiApprovalMode: session.geminiApprovalMode,
    geminiReasoning: session.geminiReasoning,
    opencodeModel: session.opencodeModel,
    opencodeApprovalMode: session.opencodeApprovalMode,
    opencodeEffort: session.opencodeEffort,
    kimiApprovalMode: session.kimiApprovalMode,
    kimiMode: session.kimiMode,
    kimiCurrentMode: session.kimiCurrentMode,
    kimiEffort: session.kimiEffort,
    kimiCurrentEffort: session.kimiCurrentEffort,
    kimiEffortOptions: nextKimiEffortOptions,
    opencodeCurrentEffort: session.opencodeCurrentEffort,
    opencodeEffortOptions: nextOpenCodeEffortOptions,
    opencodeMode: session.opencodeMode,
    opencodeCurrentMode: session.opencodeCurrentMode,
    opencodeModeOptions: nextOpenCodeModeOptions,
    id: session.id,
    lastResponseTimestamp,
    model: session.model,
    modelOptions: nextModelOptions,
    name: session.name,
    role: session.role,
    projectId: session.projectId,
    remoteId: session.remoteId,
    reasoningEffort: session.reasoningEffort,
    sandboxMode: session.sandboxMode,
    status: session.status,
    workdir: session.workdir,
  };
}

export function syncComposerSessionsStore({
  sessions,
  draftsBySessionId,
  draftAttachmentsBySessionId,
}: SyncComposerSessionsParams) {
  const previousComposerById = currentState.composerSessionsById;
  const previousRecordsById = currentState.sessionRecordsById;
  const previousSummaryById = currentState.sessionSummariesById;
  let nextComposerById: Record<string, ComposerSessionSnapshot> | null = null;
  let nextRecordsById: Record<string, Session> | null = null;
  let nextSummaryById: Record<string, SessionSummarySnapshot> | null = null;
  const seenSessionIds = new Set<string>();

  sessions.forEach((session) => {
    seenSessionIds.add(session.id);
    const previousComposer = previousComposerById[session.id];
    const nextComposer = buildComposerSessionSnapshot(
      session,
      draftsBySessionId[session.id] ?? "",
      draftAttachmentsBySessionId[session.id] ?? [],
      previousRecordsById[session.id],
      previousComposer,
    );
    if (nextComposer !== previousComposer) {
      nextComposerById ??= { ...previousComposerById };
      nextComposerById[session.id] = nextComposer;
    }

    const previousRecord = previousRecordsById[session.id];
    recordSessionStreamingTextState(session, previousRecord);
    if (previousRecord !== session) {
      nextRecordsById ??= { ...previousRecordsById };
      nextRecordsById[session.id] = session;
    }

    const previousSummary = previousSummaryById[session.id];
    const nextSummary = buildSessionSummarySnapshot(session, previousSummary);
    if (nextSummary !== previousSummary) {
      nextSummaryById ??= { ...previousSummaryById };
      nextSummaryById[session.id] = nextSummary;
    }
  });

  Object.keys(previousComposerById).forEach((sessionId) => {
    if (seenSessionIds.has(sessionId)) {
      return;
    }
    nextComposerById ??= { ...previousComposerById };
    delete nextComposerById[sessionId];
  });

  Object.keys(previousRecordsById).forEach((sessionId) => {
    if (seenSessionIds.has(sessionId)) {
      return;
    }
    nextRecordsById ??= { ...previousRecordsById };
    delete nextRecordsById[sessionId];
  });

  Object.keys(previousSummaryById).forEach((sessionId) => {
    if (seenSessionIds.has(sessionId)) {
      return;
    }
    nextSummaryById ??= { ...previousSummaryById };
    delete nextSummaryById[sessionId];
  });

  if (!nextComposerById && !nextRecordsById && !nextSummaryById) {
    return;
  }

  currentState = {
    composerSessionsById:
      nextComposerById
        ? (Object.keys(nextComposerById).length === 0
            ? EMPTY_COMPOSER_SESSIONS_BY_ID
            : nextComposerById)
        : previousComposerById,
    sessionRecordsById:
      nextRecordsById
        ? (Object.keys(nextRecordsById).length === 0
            ? EMPTY_SESSION_RECORDS_BY_ID
            : nextRecordsById)
        : previousRecordsById,
    sessionSummariesById:
      nextSummaryById
        ? (Object.keys(nextSummaryById).length === 0
            ? EMPTY_SESSION_SUMMARIES_BY_ID
            : nextSummaryById)
        : previousSummaryById,
  };
  emitStoreChange();
}

export function syncComposerSessionsStoreIncremental({
  changedSessions,
  draftsBySessionId,
  draftAttachmentsBySessionId,
  removedSessionIds = [],
}: SyncComposerSessionsStoreIncrementalParams) {
  const previousComposerById = currentState.composerSessionsById;
  const previousRecordsById = currentState.sessionRecordsById;
  const previousSummaryById = currentState.sessionSummariesById;
  let nextComposerById: Record<string, ComposerSessionSnapshot> | null = null;
  let nextRecordsById: Record<string, Session> | null = null;
  let nextSummaryById: Record<string, SessionSummarySnapshot> | null = null;

  changedSessions.forEach((session) => {
    const previousComposer = previousComposerById[session.id];
    const previousRecord = previousRecordsById[session.id];
    recordSessionStreamingTextState(session, previousRecord);
    const previousSummary = previousSummaryById[session.id];
    const nextComposer = buildComposerSessionSnapshot(
      session,
      draftsBySessionId[session.id] ?? "",
      draftAttachmentsBySessionId[session.id] ?? [],
      previousRecord,
      previousComposer,
    );
    const nextSummary = buildSessionSummarySnapshot(session, previousSummary);

    if (nextComposer !== previousComposer) {
      nextComposerById ??= { ...previousComposerById };
      nextComposerById[session.id] = nextComposer;
    }
    if (previousRecord !== session) {
      nextRecordsById ??= { ...previousRecordsById };
      nextRecordsById[session.id] = session;
    }
    if (nextSummary !== previousSummary) {
      nextSummaryById ??= { ...previousSummaryById };
      nextSummaryById[session.id] = nextSummary;
    }
  });

  removedSessionIds.forEach((sessionId) => {
    if (sessionId in previousComposerById) {
      nextComposerById ??= { ...previousComposerById };
      delete nextComposerById[sessionId];
    }
    if (sessionId in previousRecordsById) {
      nextRecordsById ??= { ...previousRecordsById };
      delete nextRecordsById[sessionId];
    }
    if (sessionId in previousSummaryById) {
      nextSummaryById ??= { ...previousSummaryById };
      delete nextSummaryById[sessionId];
    }
  });

  if (!nextComposerById && !nextRecordsById && !nextSummaryById) {
    return;
  }

  currentState = {
    composerSessionsById:
      nextComposerById
        ? (Object.keys(nextComposerById).length === 0
            ? EMPTY_COMPOSER_SESSIONS_BY_ID
            : nextComposerById)
        : previousComposerById,
    sessionRecordsById:
      nextRecordsById
        ? (Object.keys(nextRecordsById).length === 0
            ? EMPTY_SESSION_RECORDS_BY_ID
            : nextRecordsById)
        : previousRecordsById,
    sessionSummariesById:
      nextSummaryById
        ? (Object.keys(nextSummaryById).length === 0
            ? EMPTY_SESSION_SUMMARIES_BY_ID
            : nextSummaryById)
        : previousSummaryById,
  };
  emitStoreChange();
}

export function upsertSessionStoreSession({
  session,
  committedDraft,
  draftAttachments,
}: UpsertSessionStoreSessionParams) {
  const previousComposerById = currentState.composerSessionsById;
  const previousRecordsById = currentState.sessionRecordsById;
  const previousSummaryById = currentState.sessionSummariesById;
  const previousComposer = previousComposerById[session.id];
  const previousRecord = previousRecordsById[session.id];
  const previousSummary = previousSummaryById[session.id];
  recordSessionStreamingTextState(session, previousRecord);
  const nextComposer = buildComposerSessionSnapshot(
    session,
    committedDraft,
    draftAttachments,
    previousRecord,
    previousComposer,
  );
  const nextSummary = buildSessionSummarySnapshot(session, previousSummary);

  if (
    previousComposer === nextComposer &&
    previousRecord === session &&
    previousSummary === nextSummary
  ) {
    return;
  }

  currentState = {
    composerSessionsById:
      previousComposer === nextComposer
        ? previousComposerById
        : {
            ...previousComposerById,
            [session.id]: nextComposer,
          },
    sessionRecordsById:
      previousRecord === session
        ? previousRecordsById
        : {
            ...previousRecordsById,
            [session.id]: session,
          },
    sessionSummariesById:
      previousSummary === nextSummary
        ? previousSummaryById
        : {
            ...previousSummaryById,
            [session.id]: nextSummary,
          },
  };
  emitStoreChange();
}

export function removeSessionFromStore({
  sessionId,
}: RemoveSessionFromStoreParams) {
  const previousComposerById = currentState.composerSessionsById;
  const previousRecordsById = currentState.sessionRecordsById;
  const previousSummaryById = currentState.sessionSummariesById;
  if (
    !(sessionId in previousComposerById) &&
    !(sessionId in previousRecordsById) &&
    !(sessionId in previousSummaryById)
  ) {
    return;
  }

  const nextComposerById = { ...previousComposerById };
  const nextRecordsById = { ...previousRecordsById };
  const nextSummaryById = { ...previousSummaryById };
  delete nextComposerById[sessionId];
  delete nextRecordsById[sessionId];
  delete nextSummaryById[sessionId];

  currentState = {
    composerSessionsById:
      Object.keys(nextComposerById).length === 0
        ? EMPTY_COMPOSER_SESSIONS_BY_ID
        : nextComposerById,
    sessionRecordsById:
      Object.keys(nextRecordsById).length === 0
        ? EMPTY_SESSION_RECORDS_BY_ID
        : nextRecordsById,
    sessionSummariesById:
      Object.keys(nextSummaryById).length === 0
        ? EMPTY_SESSION_SUMMARIES_BY_ID
        : nextSummaryById,
  };
  emitStoreChange();
}

export function syncComposerDraftForSession({
  sessionId,
  committedDraft,
  draftAttachments,
}: SyncComposerDraftForSessionParams) {
  const session = currentState.sessionRecordsById[sessionId];
  if (!session) {
    return;
  }

  const previousComposerById = currentState.composerSessionsById;
  const previousComposer = previousComposerById[sessionId];
  const nextComposer = buildComposerSessionSnapshot(
    session,
    committedDraft,
    draftAttachments,
    session,
    previousComposer,
  );
  if (nextComposer === previousComposer) {
    return;
  }

  currentState = {
    ...currentState,
    composerSessionsById: {
      ...previousComposerById,
      [sessionId]: nextComposer,
    },
  };
  emitStoreChange();
}

export function useSessionSummariesById() {
  return useSyncExternalStore(
    subscribe,
    getSessionSummariesByIdSnapshot,
    getSessionSummariesByIdSnapshot,
  );
}

export function useSessionSummarySnapshots(sessionIds: readonly string[]) {
  const sessionIdsKey = sessionIds.join("\u0000");
  const getSnapshot = useMemo(
    () => makeSessionSummarySelectionGetter(sessionIds),
    [sessionIdsKey],
  );

  return useSyncExternalStore(subscribe, getSnapshot, getSnapshot);
}

export function useSessionSummarySnapshot(sessionId: string | null) {
  const getSnapshot = useMemo(
    () => makeSessionSummarySnapshotGetter(sessionId),
    [sessionId],
  );

  return useSyncExternalStore(
    subscribe,
    getSnapshot,
    getSnapshot,
  );
}

export function useSessionRecordSnapshot(sessionId: string | null) {
  const getSnapshot = useMemo(
    () => makeSessionRecordSnapshotGetter(sessionId),
    [sessionId],
  );

  return useSyncExternalStore(
    subscribe,
    getSnapshot,
    getSnapshot,
  );
}

export function useComposerSessionSnapshot(sessionId: string | null) {
  const getSnapshot = useMemo(
    () => makeComposerSessionSnapshotGetter(sessionId),
    [sessionId],
  );

  return useSyncExternalStore(
    subscribe,
    getSnapshot,
    getSnapshot,
  );
}

export function resetSessionStoreForTesting() {
  currentState = INITIAL_STATE;
  resetSessionStreamingTextStateForTesting();
  emitStoreChange();
}

export function getComposerSessionSnapshotForTesting(sessionId: string) {
  return currentState.composerSessionsById[sessionId] ?? null;
}

export function getSessionRecordSnapshotForTesting(sessionId: string) {
  return currentState.sessionRecordsById[sessionId] ?? null;
}

export function getSessionSummarySnapshotForTesting(sessionId: string) {
  return currentState.sessionSummariesById[sessionId] ?? null;
}
