// Owns the permanently reserved trailing activity line and its status label.
// New feature mounted by SessionPaneView, not a split of an existing module.
// Does not own cards, stream tracking, announcements, or scroll writes.
import { useContext, useMemo } from "react";
import { resolveSessionActivity, type SessionActivityOptions } from "./panels/AgentSessionPanel.waiting-indicator";
import { runnableQueuedPrompts } from "./queued-prompt-runnable";
import { isSessionAtLiveTail } from "./session-live-tail";
import { TestRunWaitsContext } from "./test-run-waits-context";
import type { Session } from "./types";
import { useTemporaryConversationNotices } from "./use-temporary-conversation-notices";
import "./transcript-activity-slot.css";

type ActivityInputs = Omit<SessionActivityOptions, "session"> & {
  delegationWaitIds?: readonly string[];
};
type ActivitySlotProps = { session: Session | null } & ActivityInputs;
const WAITING_LABEL = "Waiting";

function transcriptActivity(session: Session | null, inputs: ActivityInputs) {
  if (!session) return null;
  switch (resolveSessionActivity({ session, ...inputs }).state) {
    case "working":
      return { key: "working", label: "Agent is working" };
    case "sending":
      return { key: "sending", label: "Agent is working" };
    case "queued":
      return { key: JSON.stringify(["queued", runnableQueuedPrompts(session)[0]?.id]), label: "Agent is working" };
    case "waiting":
      return { key: "waiting", label: WAITING_LABEL };
    case "stopping":
      return { key: "stopping", label: "Agent is stopping" };
    default:
      return null;
  }
}

export function transcriptActivityLabel(session: Session | null, inputs: ActivityInputs = {}): string | null {
  if (!session || !isSessionAtLiveTail(session)) return null;
  return transcriptActivity(session, inputs)?.label ?? null;
}

export function TranscriptActivitySlot(props: ActivitySlotProps) {
  return <TimedTranscriptActivitySlot key={props.session?.id} {...props} />;
}

function TimedTranscriptActivitySlot({ session, ...inputs }: ActivitySlotProps) {
  // Wait identity is separate from the elapsed time and progress details
  // refreshed by the composer-adjacent strip.
  const { waits } = useContext(TestRunWaitsContext);
  const sessionId = session?.id;
  const runWaitIds = useMemo(
    () => waits.filter(wait => wait.sessionId === sessionId).map(wait => wait.id),
    [sessionId, waits],
  );
  const atLiveTail = session !== null && isSessionAtLiveTail(session);
  const current = transcriptActivity(session, {
    ...inputs,
    testRunWaitPrompt: session?.status === "idle" && runWaitIds.length > 0 ? "Waiting for test runs" : null,
  });
  const currentKey = current?.key;
  const currentLabel = current?.label;
  const { delegationWaitIds } = inputs;
  const active = useMemo(() => {
    const notices = new Map<string, string>();
    if (!currentKey || !currentLabel) return notices;
    if (currentKey === "waiting") {
      for (const id of delegationWaitIds ?? []) notices.set(`delegation:${id}`, currentLabel);
      for (const id of runWaitIds) notices.set(`run:${id}`, currentLabel);
    }
    if (notices.size === 0) notices.set(currentKey, currentLabel);
    return notices;
  }, [currentKey, currentLabel, delegationWaitIds, runWaitIds]);
  // Only active work appears immediately. Brief waits stay out of the transcript.
  const { displayed } = useTemporaryConversationNotices(active, {
    canDisplay: atLiveTail, limit: 1, immediateKey: "working",
  });
  return <TranscriptActivityLine label={displayed.values().next().value ?? null} />;
}

export function TranscriptActivityLine({ label }: { label: string | null }) {
  return (
    <div
      className="transcript-activity-slot"
      data-waiting={String(label !== null)}
      // The activity strip owns announcements. This duplicate is visual only.
      aria-hidden="true"
    >
      {label ? (
        <span className="message-activity-status" data-activity={label === WAITING_LABEL ? "waiting" : "running"}>
          <span className="message-activity-label">{label}</span>
          <span className="message-activity-squares" aria-hidden="true">
            <span />
            <span />
            <span />
          </span>
        </span>
      ) : null}
    </div>
  );
}
