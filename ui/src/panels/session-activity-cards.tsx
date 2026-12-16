// Owns: fixed composer-adjacent activity status and in-flow queued-prompt cards.
// Does not own: session state, transcript virtualization, or scroll authority.
// Split from: ui/src/panels/AgentSessionPanel.tsx.
// Transient agent activity must never add or remove transcript height.

import { memo, useId } from "react";
import { useSessionWaits } from "../session-waits-context";
import {
  DELEGATION_FAN_IN_AUTHOR_LABEL,
  isDelegationFanInText,
} from "../delegation-fan-in";
import { DelegationFanInMessage } from "../delegation-fan-in-message";
import { ExpandedPromptPanel } from "../ExpandedPromptPanel";
import {
  isPeerMessageBatch,
  LongPeerMessage,
  PEER_MESSAGE_BATCH_AUTHOR_LABEL,
  shouldCollapseLongPeerText,
} from "../long-peer-message";
import { MailboxMessageLink } from "../mailbox-message-link";
import { renderPlainTextWithSoftBreaks } from "../plain-text-wrapping";
import type { SearchHighlightTone } from "../search-highlight";
import type { PendingPrompt, Session } from "../types";
import {
  resolveSessionActivity,
  type SessionActivityOptions,
} from "./AgentSessionPanel.waiting-indicator";
import { queuePausedCardText, resolveQueuePauseCause } from "./queue-pause-cause";
import {
  MessageAttachmentList,
  MessageMeta,
  imageAttachmentSummaryLabel,
  promptCommandMetaLabel,
} from "./session-message-leaves";

export function SessionActivityStrip(options: SessionActivityOptions) {
  const contextWaits = useSessionWaits(options.session.id);
  const sessionWaits =
    options.sessionWaits ??
    (options.session.status === "idle" ? contextWaits : undefined);
  const activity = resolveSessionActivity({ ...options, sessionWaits });
  const announcement = activity;
  const tooltipId = useId();
  return (
    <div
      className="session-activity-strip"
      data-state={activity.state}
      data-animated={activity.animated ? "true" : "false"}
      tabIndex={0}
      aria-describedby={tooltipId}
    >
      <span className="session-activity-strip-track" aria-hidden="true">
        <span className="session-activity-strip-fill" />
      </span>
      <span
        className="visually-hidden"
        role="status"
        aria-live="polite"
        aria-atomic="true"
      >
        {announcement.label}
        {announcement.prompt ? `: ${announcement.prompt}` : ""}
      </span>
      <div className="activity-tooltip" role="tooltip" id={tooltipId}>
        <div className="activity-tooltip-label">{activity.label}</div>
        <p>{activity.prompt ?? "No current prompt"}</p>
      </div>
    </div>
  );
}

// Resume stays available until the backend releases its queue latch.
// The text describes the ordinary explicit pause and its stored preview.
export function QueuePausedIndicator({
  agent,
  preview,
  queuedCount,
  onResume,
}: {
  agent: Session["agent"];
  preview: string;
  queuedCount: number;
  onResume?: () => void;
}) {
  const { heading, detail, waiting } = queuePausedCardText(
    resolveQueuePauseCause(preview),
    agent,
    queuedCount,
  );

  return (
    <article
      className="activity-card activity-card-queue-paused"
      role="status"
      aria-live="polite"
    >
      <details className="queue-pause-details">
        <summary title={heading}>{heading}</summary>
        {detail && <p>{detail}</p>}
        <p>{waiting}</p>
      </details>
      {onResume ? (
        <button
          className="queue-resume-button"
          type="button"
          onClick={onResume}
          aria-label="Resume queued prompts"
        >
          Resume
        </button>
      ) : null}
    </article>
  );
}

export const PendingPromptCard = memo(
  function PendingPromptCard({
    prompt,
    sessionId,
    onCancel,
    cancelDisabled = false,
    onOpenMailbox,
    searchQuery = "",
    searchHighlightTone = "match",
  }: {
    prompt: PendingPrompt;
    sessionId: string;
    onCancel?: () => void;
    cancelDisabled?: boolean;
    onOpenMailbox: (mailboxId: string) => void;
    searchQuery?: string;
    searchHighlightTone?: SearchHighlightTone;
  }) {
    const commandLabel = promptCommandMetaLabel(
      prompt.text,
      prompt.expandedText,
    );
    const isDelegationFanIn =
      !prompt.source && isDelegationFanInText(prompt.text);
    const isPeerBatch = isPeerMessageBatch(prompt.source);
    const mailboxSource =
      prompt.source?.kind === "mailbox" ? prompt.source.mailbox : null;
    const shouldCollapsePeerMessage = shouldCollapseLongPeerText(prompt);

    return (
      <article className="message-card bubble bubble-you pending-prompt-card">
        <div className="pending-prompt-header">
          <MessageMeta
            author="you"
            timestamp={prompt.timestamp}
            sourceName={
              isDelegationFanIn
                ? DELEGATION_FAN_IN_AUTHOR_LABEL
                : isPeerBatch
                  ? PEER_MESSAGE_BATCH_AUTHOR_LABEL
                  : prompt.source?.name
            }
            sourceSessionId={
              prompt.source?.kind === "mailbox"
                ? prompt.source.sessionId
                : undefined
            }
            trailing={
              commandLabel ? (
                <span className="message-meta-tag">{commandLabel}</span>
              ) : undefined
            }
          />
          {onCancel ? (
            <button
              className="pending-prompt-dismiss"
              type="button"
              disabled={cancelDisabled}
              onClick={onCancel}
              aria-label="Cancel queued prompt"
            >
              x
            </button>
          ) : null}
        </div>
        {prompt.attachments && prompt.attachments.length > 0 ? (
          <MessageAttachmentList
            attachments={prompt.attachments}
            searchQuery={searchQuery}
            searchHighlightTone={searchHighlightTone}
          />
        ) : null}
        {mailboxSource ? (
          <MailboxMessageLink
            senderName={prompt.source?.name ?? "Mailbox"}
            sessionId={sessionId}
            source={mailboxSource}
            onOpenMailbox={onOpenMailbox}
          />
        ) : prompt.text ? (
          isDelegationFanIn ? (
            <DelegationFanInMessage
              text={prompt.text}
              storageKey={prompt.id}
              searchQuery={searchQuery}
              searchHighlightTone={searchHighlightTone}
            />
          ) : shouldCollapsePeerMessage ? (
            <LongPeerMessage
              text={prompt.text}
              storageKey={prompt.id}
              searchQuery={searchQuery}
              searchHighlightTone={searchHighlightTone}
            />
          ) : (
            <>
              <p className="plain-text-copy">
                {renderPlainTextWithSoftBreaks(
                  prompt.text,
                  searchQuery,
                  searchHighlightTone,
                )}
              </p>
              {prompt.expandedText ? (
                <ExpandedPromptPanel
                  expandedText={prompt.expandedText}
                  storageKey={prompt.id}
                  searchQuery={searchQuery}
                  searchHighlightTone={searchHighlightTone}
                />
              ) : null}
            </>
          )
        ) : (
          <p className="support-copy">
            {imageAttachmentSummaryLabel(prompt.attachments?.length ?? 0)}
          </p>
        )}
      </article>
    );
  },
  (previous, next) =>
    previous.prompt === next.prompt &&
    previous.cancelDisabled === next.cancelDisabled &&
    Boolean(previous.onCancel) === Boolean(next.onCancel) &&
    previous.sessionId === next.sessionId &&
    previous.onOpenMailbox === next.onOpenMailbox &&
    previous.searchQuery === next.searchQuery &&
    previous.searchHighlightTone === next.searchHighlightTone,
);
