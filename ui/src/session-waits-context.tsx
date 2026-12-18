// App-scoped React context exposing the host-projected unified wait views
// (`StateResponse.sessionWaits` + `sessionWaitsUpdated` deltas) to session
// panes, canvas cards, and activity strips with zero timers or HTTP reads.

import { createContext, useContext } from "react";
import {
  canStopSessionWait,
  formatSessionWaitsPrompt,
  isActiveSessionWait,
  type SessionWaitsMap,
  type SessionWaitView,
} from "./session-waits";
import type { SessionStatus } from "./types";

export const EMPTY_SESSION_WAITS_MAP: SessionWaitsMap = {};
export const EMPTY_SESSION_WAITS: readonly SessionWaitView[] = [];

export const SessionWaitsContext = createContext<SessionWaitsMap>(EMPTY_SESSION_WAITS_MAP);

export function useSessionWaits(sessionId: string | undefined): readonly SessionWaitView[] {
  const map = useContext(SessionWaitsContext);
  if (!sessionId) {
    return EMPTY_SESSION_WAITS;
  }
  return map[sessionId] ?? EMPTY_SESSION_WAITS;
}

export function useHasPendingSessionWait(sessionId: string | undefined): boolean {
  return canStopSessionWait(useSessionWaits(sessionId));
}

export function SessionWaitIndicator({
  sessionId,
  status,
}: {
  sessionId: string;
  status: SessionStatus;
}) {
  const waits = useSessionWaits(sessionId);
  if (status !== "idle") {
    return null;
  }
  const prompt = formatSessionWaitsPrompt(waits.filter(isActiveSessionWait));
  return prompt ? (
    <span className="test-run-wait-indicator" title={prompt}>
      {prompt}
    </span>
  ) : null;
}
