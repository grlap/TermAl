// Retained wire-compatibility contexts for raw test-run wait records and
// resume-dispatch failure notices. Unified wait display consumes
// `SessionWaitsContext` (`session-waits-context.tsx`) with zero HTTP fetches.
import { createContext, useContext } from "react";
import type { TestRunWaitRecord, TestRunWaitFailures } from "./test-run-waits";
import type { TestRunSummary } from "./test-runs";
import type { TestRunViewRevision } from "./test-run-overview";

export const EMPTY_TEST_RUN_WAITS: {
  waits: readonly TestRunWaitRecord[]; runs: readonly TestRunSummary[];
  viewRevision?: TestRunViewRevision;
} = { waits: [], runs: [] };
export const TestRunWaitsContext = createContext(EMPTY_TEST_RUN_WAITS);

export const NO_TEST_RUN_WAITING_SESSIONS: ReadonlySet<string> = new Set();
export const TestRunWaitingSessionsContext = createContext(NO_TEST_RUN_WAITING_SESSIONS);

export function useHasPendingTestRunWait(sessionId: string | undefined) {
  const waitingSessions = useContext(TestRunWaitingSessionsContext);
  return !!sessionId && waitingSessions.has(sessionId);
}

export const TestRunWaitFailuresContext = createContext<{
  failures: TestRunWaitFailures; dismiss: (sessionId: string) => void;
}>({ failures: {}, dismiss: () => {} });

// Kept outside the transcript and independent of transient connection health.
// Survives ordinary deltas/snapshots and tab changes until explicitly dismissed.
// Only one mounted notice per failure should announce: the pane toolbar does;
// the board passes announce={false} so screen readers hear it once.
export function TestRunWaitFailureNotice({ sessionId, announce = true }: { sessionId: string; announce?: boolean }) {
  const { failures, dismiss } = useContext(TestRunWaitFailuresContext);
  const failure = failures[sessionId];
  if (!failure) return null;
  return <details className="test-run-wait-failure">
    <summary><span role={announce ? "status" : undefined}>Test-run resume failed</span></summary>
    <p title={failure.error}>{failure.error}</p>
    <button type="button" onClick={event => { event.stopPropagation(); dismiss(sessionId); }}
      aria-label="Dismiss test-run resume failure">Dismiss</button>
  </details>;
}
