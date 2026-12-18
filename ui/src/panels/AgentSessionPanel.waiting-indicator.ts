// Owns: resolving the activity strip's state, label, and prompt context.
// Does not own: transcript content, scroll authority, or activity rendering.
// Split from: ui/src/panels/AgentSessionPanel.tsx.
// Activity presentation uses explicit session state, never transcript residency.
import { runnableQueuedPrompts } from "../queued-prompt-runnable";
import { describeSessionWaitActivity, formatSessionWaitsPrompt, type SessionWaitView } from "../session-waits";
import type { Session } from "../types";

export type SessionActivitySource = Pick<
  Session,
  "agent" | "status" | "liveActivity" | "pendingPrompts" | "promptDeliveries" | "queuePaused"
> & { id?: string };

type SessionActivityState =
  | "idle"
  | "working"
  | "sending"
  | "stopping"
  | "approval"
  | "waiting"
  | "queued"
  | "paused"
  | "error";

export type SessionActivityOptions = {
  session: SessionActivitySource;
  isSending?: boolean;
  isStopping?: boolean;
  sessionWaits?: readonly SessionWaitView[];
};

export function resolveSessionActivity({
  session,
  isSending = false,
  isStopping = false,
  sessionWaits = [],
}: SessionActivityOptions) {
  const prompt = session.liveActivity?.prompt.trim() || null;
  // Delivery history rows never run again, so only runnable rows can make the
  // session wait on a paused queue or start its next turn.
  const runnable = runnableQueuedPrompts(session);
  const pendingPrompt = runnable[0]?.text.trim() || null;
  const describe = (
    state: SessionActivityState,
    label: string,
    context: string | null = null,
    animated = false,
  ) => ({ state, label: `${session.agent} ${label}`, prompt: context, animated });

  const receipts = sessionWaits.filter((wait) => wait.resume);
  const busyContext = (current: string | null) => {
    const reports = receipts.filter((wait) => wait.delivery !== "stopped");
    return [current, formatSessionWaitsPrompt(reports)].filter(Boolean).join(" · ") || null;
  };

  if (isStopping || session.status === "stopping") {
    return describe("stopping", "is stopping", busyContext(prompt), true);
  }
  if (session.status === "approval") {
    return describe("approval", "is waiting for approval or input", busyContext(prompt));
  }
  if (session.status === "active") {
    return describe("working", "is working", busyContext(prompt), true);
  }
  if (isSending) {
    // An in-flight send is explicit local state. Old output is irrelevant.
    return describe("sending", "is sending a prompt", busyContext(null), true);
  }
  const waitActivity = describeSessionWaitActivity(sessionWaits);
  if (session.status === "error") {
    return describe("error", "encountered an error", formatSessionWaitsPrompt(receipts));
  }
  if (session.queuePaused && runnable.length > 0) {
    const context = [pendingPrompt, formatSessionWaitsPrompt(receipts)].filter(Boolean).join(" · ");
    return describe("paused", "has a paused queue", context || null);
  }
  if (waitActivity) {
    return describe("waiting", waitActivity.label, waitActivity.prompt);
  }
  if (runnable.length > 0) {
    return describe("queued", "is starting the next turn", pendingPrompt, true);
  }
  return describe("idle", "is idle", formatSessionWaitsPrompt(receipts));
}
