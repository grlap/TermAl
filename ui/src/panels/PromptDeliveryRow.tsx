// Owns the compact delivery status, full reason and prompt disclosure.
// SessionQueueStatus owns queue policy and the readable interval.
// Split from ui/src/panels/AgentSessionPanel.tsx.

import { useId, useLayoutEffect, useRef, useState, type MouseEvent, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { useStableEvent } from "./use-stable-event";
import "./prompt-delivery-row.css";

export function PromptDeliveryRow({
  label,
  reason,
  onDismiss,
  promptContent,
  searchRevealQuery,
  collapseVersion,
  onFirstVisible,
}: {
  label: string;
  reason: string;
  onDismiss?: () => void;
  promptContent?: ReactNode;
  searchRevealQuery: string | null;
  collapseVersion: number;
  onFirstVisible?: () => void;
}) {
  const promptId = useId();
  const [disclosure, setDisclosure] = useState({ manual: false, hideSearch: false, searchRevealQuery, collapseVersion });
  const expanded = disclosure.manual || (searchRevealQuery !== null && !disclosure.hideSearch);
  // The active match must be visible when the pane's layout effect scrolls to it.
  if (disclosure.collapseVersion !== collapseVersion) {
    setDisclosure({ manual: false, hideSearch: true, searchRevealQuery, collapseVersion });
  } else if (disclosure.searchRevealQuery !== searchRevealQuery) {
    setDisclosure({ ...disclosure, hideSearch: false, searchRevealQuery });
  }

  const headerRef = useRef<HTMLDivElement>(null);
  const labelRef = useRef<HTMLElement>(null);
  const reasonRef = useRef<HTMLSpanElement>(null);
  const tooltipRef = useRef<HTMLSpanElement>(null);
  const [reasonFocused, setReasonFocused] = useState(false);
  const [reasonHovered, setReasonHovered] = useState(false);
  const showReason = reasonFocused || reasonHovered;
  const awaitingPresentation = !!onFirstVisible;
  const reportPresentation = useStableEvent(() => onFirstVisible?.());

  useLayoutEffect(() => {
    const label = labelRef.current;
    const list = label?.closest<HTMLElement>(".queue-status-list");
    if (!awaitingPresentation || !label || !list) return;
    const reportIfReadable = () => {
      const bounds = label.getBoundingClientRect();
      const viewport = list.getBoundingClientRect();
      if (bounds.height > 0 && bounds.width > 0 && bounds.top >= viewport.top && bounds.bottom <= viewport.bottom &&
          bounds.left >= viewport.left && bounds.right <= viewport.right && label.scrollWidth <= label.clientWidth) {
        reportPresentation();
        return true;
      }
      return false;
    };
    if (reportIfReadable()) return;
    if (typeof IntersectionObserver === "undefined") {
      const resize = typeof ResizeObserver === "undefined" ? null : new ResizeObserver(reportIfReadable);
      resize?.observe(list);
      resize?.observe(label);
      list.addEventListener("scroll", reportIfReadable);
      window.addEventListener("resize", reportIfReadable);
      return () => {
        resize?.disconnect();
        list.removeEventListener("scroll", reportIfReadable);
        window.removeEventListener("resize", reportIfReadable);
      };
    }
    let observing = true;
    const observer = new IntersectionObserver(entries => {
      if (observing && entries.some(entry => entry.isIntersecting && entry.intersectionRatio >= 1 &&
          entry.boundingClientRect.width > 0 && entry.boundingClientRect.height > 0) &&
          label.scrollWidth <= label.clientWidth) reportPresentation();
    }, { root: list, threshold: 1 });
    observer.observe(label);
    return () => { observing = false; observer.disconnect(); };
  }, [awaitingPresentation, reportPresentation]);

  useLayoutEffect(() => {
    const header = headerRef.current;
    const trigger = reasonRef.current;
    const tooltip = tooltipRef.current;
    if (!showReason || !header || !trigger || !tooltip) return;

    const scrollport = trigger.closest<HTMLElement>(".queue-status-list, .message-stack");
    const isTriggerVisible = ({ top, bottom }: DOMRect) => {
      if (!scrollport) return true;
      const clipTop = scrollport.getBoundingClientRect().top + scrollport.clientTop;
      return bottom > clipTop && top < clipTop + scrollport.clientHeight;
    };

    function dismissReason() {
      setReasonFocused(false);
      setReasonHovered(false);
    }

    const positionTooltip = () => {
      const triggerRect = trigger.getBoundingClientRect();
      if (!isTriggerVisible(triggerRect)) {
        dismissReason();
        return;
      }
      const { left, width } = header.getBoundingClientRect();
      const { top, bottom } = triggerRect;
      const roomAbove = top;
      const roomBelow = document.documentElement.clientHeight - bottom;
      tooltip.style.left = `${left}px`;
      tooltip.style.width = `${width}px`;
      const above = tooltip.scrollHeight <= roomAbove || roomAbove >= roomBelow;
      tooltip.style.maxHeight = `${Math.max(0, above ? roomAbove : roomBelow)}px`;
      tooltip.style.top = `${above ? top - tooltip.getBoundingClientRect().height : bottom}px`;
    };

    const dismissOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        // A scroll can clip the trigger before the scroll listener runs.
        if (isTriggerVisible(trigger.getBoundingClientRect())) event.stopPropagation();
        dismissReason();
      }
    };

    positionTooltip();
    const resize = typeof ResizeObserver === "undefined" ? null : new ResizeObserver(positionTooltip);
    resize?.observe(header);
    if (scrollport) resize?.observe(scrollport);
    window.addEventListener("resize", positionTooltip);
    window.addEventListener("scroll", positionTooltip, true);
    document.addEventListener("keydown", dismissOnEscape, true);
    return () => {
      resize?.disconnect();
      window.removeEventListener("resize", positionTooltip);
      window.removeEventListener("scroll", positionTooltip, true);
      document.removeEventListener("keydown", dismissOnEscape, true);
    };
  }, [showReason, reason]);

  function leaveReason(event: MouseEvent) {
    const next = event.relatedTarget;
    if (next instanceof Node &&
        (reasonRef.current?.contains(next) || tooltipRef.current?.contains(next))) return;
    setReasonHovered(false);
  }

  return (
    <article className="prompt-delivery-row" aria-label="Prompt delivery status">
      <div className="prompt-delivery-row-header" ref={headerRef}>
        {promptContent ? (
          <button
            className="prompt-delivery-row-toggle"
            type="button"
            aria-label={expanded ? "Hide prompt" : "Show prompt"}
            aria-expanded={expanded}
            aria-controls={promptId}
            onClick={() => setDisclosure({ ...disclosure, manual: !expanded, hideSearch: expanded })}
          >
            <span aria-hidden="true" />
          </button>
        ) : null}
        <strong ref={labelRef} className="prompt-delivery-row-label" title={label}>{label}</strong>
        <span
          className="prompt-delivery-row-reason"
          ref={reasonRef}
          tabIndex={0}
          onFocus={() => setReasonFocused(true)}
          onBlur={() => setReasonFocused(false)}
          onMouseEnter={() => setReasonHovered(true)}
          onMouseLeave={leaveReason}
        >
          <span className="prompt-delivery-row-reason-text">{reason}</span>
        </span>
        {onDismiss ? (
          <button
            className="queue-resume-button prompt-delivery-row-dismiss"
            type="button"
            title="Remove this row from the queue. The prompt is never sent again; its delivery record stays."
            onClick={onDismiss}
          >
            Dismiss
          </button>
        ) : null}
      </div>
      {promptContent ? (
        <div id={promptId} hidden={!expanded}>{expanded ? promptContent : null}</div>
      ) : null}
      {showReason ? createPortal(
        <span
          className="prompt-delivery-row-tooltip"
          ref={tooltipRef}
          role="tooltip"
          aria-hidden="true"
          onMouseEnter={() => setReasonHovered(true)}
          onMouseLeave={leaveReason}
        >
          {reason}
        </span>,
        document.body,
      ) : null}
    </article>
  );
}
