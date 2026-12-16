// Wire types and delta reducer for registered run waits. Display text is
// rendered from the unified host-projected `SessionWaitView` (`session-waits.ts`).

export interface TestRunWaitRecord {
  id: string;
  sessionId: string;
  runIds: string[];
  mode: "all" | "any";
  createdAt: string;
  title?: string | null;
  runs: { runId: string; runDir: string; preset: "full" | "focused" | "live"; worktree: string; ownerSessionId: string | null; startedAt: string | null }[];
}
export type TestRunWaitDelta =
  | { type: "testRunWaitCreated"; revision: number; serverInstanceId: string; wait: TestRunWaitRecord }
  | { type: "testRunWaitConsumed"; revision: number; serverInstanceId: string; waitId: string; sessionId: string;
      reason: "completed" | "sessionStopped" | "sessionUnavailable" | "sessionRemoved" }
  // serverInstanceId is absent from backends before the field was added.
  | { type: "testRunWaitResumeDispatchFailed"; revision: number; sessionId: string; error: string; serverInstanceId?: string };

export type TestRunWaitFailure = Extract<TestRunWaitDelta, { type: "testRunWaitResumeDispatchFailed" }>;
export type TestRunWaitFailures = Readonly<Record<string, TestRunWaitFailure>>;

export function applyTestRunWaitDelta(waits: readonly TestRunWaitRecord[], delta: TestRunWaitDelta) {
  if (delta.type === "testRunWaitResumeDispatchFailed") return waits;
  if (delta.type === "testRunWaitConsumed") return waits.filter(wait => wait.id !== delta.waitId);
  return [...waits.filter(wait => wait.id !== delta.wait.id), delta.wait];
}
