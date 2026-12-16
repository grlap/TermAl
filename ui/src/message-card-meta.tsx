// Owns the shared message metadata row and text-message attachment chips.
// Does not own message-type switchboard rendering, Markdown/code rendering, or marker menu placement.
// Split from ui/src/message-cards.tsx.

import type { ReactNode } from "react";
import { formatByteSize } from "./app-utils";
import {
  renderHighlightedText,
  type SearchHighlightTone,
} from "./search-highlight";
import type { ImageAttachment } from "./types";
import { MessageSourceSessionName } from "./message-source-session-navigation";
import {
  useIsMessageMetaMarkerMenuTriggerEnabled,
  useMessageMetaResponseBoardDragStart,
} from "./message-meta-marker-menu-context";

// STATUS needs the full host-local reply stamp. Keep cards on the same clock
// without converting it to the viewer's time zone or guessing a legacy date.
export function formatMessageClock(timestamp: string): string {
  return timestamp.replace(/^\d{4}-\d{2}-\d{2} (\d{2}:\d{2}:\d{2})$/, "$1");
}

export function promptCommandMetaLabel(
  text: string,
  expandedText?: string | null,
) {
  return expandedText && text.trim().startsWith("/") ? "Command" : null;
}

export function MessageAttachmentList({
  attachments,
  searchQuery = "",
  searchHighlightTone = "match",
}: {
  attachments: ImageAttachment[];
  searchQuery?: string;
  searchHighlightTone?: SearchHighlightTone;
}) {
  return (
    <div className="message-attachment-list">
      {attachments.map((attachment, index) => (
        <div
          key={`${attachment.fileName}-${attachment.byteSize}-${index}`}
          className="message-attachment-chip"
        >
          <strong className="message-attachment-name">
            {renderHighlightedText(
              attachment.fileName,
              searchQuery,
              searchHighlightTone,
            )}
          </strong>
          <span className="message-attachment-meta">
            {formatByteSize(attachment.byteSize)} {"\u00b7"}{" "}
            {renderHighlightedText(
              attachment.mediaType,
              searchQuery,
              searchHighlightTone,
            )}
          </span>
        </div>
      ))}
    </div>
  );
}

export function MessageMeta({
  author,
  timestamp,
  trailing,
  sourceName,
  sourceSessionId,
}: {
  author: string;
  timestamp: string;
  trailing?: ReactNode;
  // Peer sender name for messages delivered via `termal_send_to_session`.
  // When set on a user-authored message the label shows this instead of "You".
  sourceName?: string | null;
  sourceSessionId?: string | null;
}) {
  const isUser = author === "you";
  const trimmedSourceName =
    typeof sourceName === "string" ? sourceName.trim() : "";
  // A peer message keeps the user bubble styling but is labelled with the
  // sender's session name; an empty/absent name falls back to "You".
  const displayName = isUser ? trimmedSourceName || "You" : author === "system" ? "System" : "Agent";
  const enableMarkerMenuTrigger = useIsMessageMetaMarkerMenuTriggerEnabled();
  const responseBoardDragStart = useMessageMetaResponseBoardDragStart();
  const isMarkerMenuTrigger = enableMarkerMenuTrigger;
  const markerMenuLabel = `${displayName}, open marker actions`;
  const markerMenuTitle = isUser
    ? `Open marker actions for ${trimmedSourceName ? `${displayName}'s` : "your"} message`
    : `Open marker actions for ${author === "system" ? "system" : "assistant"} message`;
  const authorClassName = `message-meta-author ${isUser ? "message-meta-author-user" : "message-meta-author-agent"}`;
  const authorLabel = (
    <span
      className={authorClassName}
      role={isMarkerMenuTrigger ? "button" : undefined}
      tabIndex={isMarkerMenuTrigger ? 0 : undefined}
      aria-haspopup={isMarkerMenuTrigger ? "menu" : undefined}
      aria-label={isMarkerMenuTrigger ? markerMenuLabel : undefined}
      title={isMarkerMenuTrigger ? markerMenuTitle : undefined}
      data-conversation-marker-menu-trigger={isMarkerMenuTrigger || undefined}
    >
      {displayName}
    </span>
  );

  return (
    <div
      className="message-meta"
      draggable={responseBoardDragStart ? true : undefined}
      onDragStart={responseBoardDragStart ?? undefined}
    >
      {isUser && trimmedSourceName && sourceSessionId ? (
        <MessageSourceSessionName
          sessionId={sourceSessionId}
          name={displayName}
          className={authorClassName}
          markerMenuTrigger={isMarkerMenuTrigger}
          fallback={authorLabel}
        />
      ) : (
        authorLabel
      )}
      <span className="message-meta-end">
        {trailing}
        <span>{formatMessageClock(timestamp)}</span>
      </span>
    </div>
  );
}
