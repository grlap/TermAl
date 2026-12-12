// Owns measured run-row rendering and keyboard traversal. Logical filtering,
// canonical history and selected evidence remain with the panel and its reader.
import { Fragment, useLayoutEffect, useMemo, useRef, useState, type KeyboardEvent } from "react";
import { testRunTrackingLabel, type TestRunSummary } from "../test-runs";
import { TestRunDuration, TestRunUncertainty } from "./TestRunDetails";
import { useWorkWindow } from "./use-work-window";

const startFormat = new Intl.DateTimeFormat(undefined, {
  month: "short", day: "numeric", hour: "2-digit", minute: "2-digit",
});

function RunStart({ run }: { run: TestRunSummary }) {
  if (!run.startedAt) return null;
  const start = Date.parse(run.startedAt);
  if (!Number.isFinite(start)) return null;
  const origin = run.startTimeOrigin === "hostCommandStart" ? "Command start observed" : "Started";
  return <time dateTime={run.startedAt} title={`${origin}: ${run.startedAt}`}>
    {origin} {startFormat.format(start)}
  </time>;
}

export function TestRunList({ runs, names, selectedId, onSelect, queryKey, ready, onVisible }: {
  runs: readonly TestRunSummary[];
  names: ReadonlyMap<string, string>;
  selectedId: string | null;
  onSelect: (id: string) => void;
  queryKey: string;
  ready: boolean;
  onVisible?: (ids: readonly string[]) => void;
}) {
  const viewport = useRef<HTMLDivElement>(null);
  const keys = useMemo(() => runs.map(run => run.runId), [runs]);
  const window = useWorkWindow(keys, viewport, selectedId ?? undefined);
  const visibleKey = JSON.stringify(window.indices.map(index => keys[index]));
  useLayoutEffect(() => { onVisible?.(JSON.parse(visibleKey) as string[]); }, [visibleKey, onVisible]);
  const previousQuery = useRef(queryKey);
  const [pendingFocus, setPendingFocus] = useState<{ key: string; keys: readonly string[] } | null>(null);
  useLayoutEffect(() => {
    if (previousQuery.current === queryKey) return;
    previousQuery.current = queryKey;
    setPendingFocus(null);
    if (viewport.current) viewport.current.scrollTop = 0;
    if (keys[0]) window.reveal(keys[0]);
  });
  useLayoutEffect(() => {
    if (!pendingFocus) return;
    // A reveal is consumed once. A changed query/live order cannot focus a
    // different row later, after the user has moved to a filter or detail.
    setPendingFocus(null);
    if (pendingFocus.keys !== keys) return;
    const node = Array.from(viewport.current?.querySelectorAll<HTMLElement>("[data-work-window-key]") ?? [])
      .find(element => element.dataset.workWindowKey === pendingFocus.key);
    node?.querySelector<HTMLButtonElement>(".test-run-row")?.focus({ preventScroll: true });
  }, [pendingFocus, keys]);
  const onKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if (!window.enabled || event.key !== "Tab" || event.altKey || event.ctrlKey || event.metaKey
      || !(event.target instanceof Element)) return;
    const current = event.target.closest<HTMLElement>("[data-work-window-key]");
    if (!current) return;
    const index = keys.indexOf(current.dataset.workWindowKey!) + (event.shiftKey ? -1 : 1);
    const key = keys[index];
    if (!key) return; // Native Tab leaves the list at its logical boundaries.
    event.preventDefault();
    const mounted = Array.from(viewport.current?.querySelectorAll<HTMLElement>("[data-work-window-key]") ?? [])
      .find(element => element.dataset.workWindowKey === key);
    const button = mounted?.querySelector<HTMLButtonElement>(".test-run-row");
    if (button) { setPendingFocus(null); button.focus(); return; }
    setPendingFocus({ key, keys });
    window.reveal(key);
  };
  const spacer = (height: number) => height > 0 ? <div aria-hidden="true" style={{ height }} /> : null;
  return <div ref={viewport} className="test-runs-list" role="list" aria-label="Discovered runs" onKeyDown={onKeyDown}>
    <div ref={window.content}>
      {!runs.length ? <p>{ready ? "No test runs match these filters." : "Waiting for the test-run index…"}</p> :
        window.indices.map((index, position) => {
          const run = runs[index];
          return <Fragment key={run.runId}>{spacer(window.before(position))}
            <div ref={window.rowRef(run.runId)} className="test-run-list-item" role="listitem"
              aria-posinset={index + 1} aria-setsize={runs.length}>
              <button type="button" className="test-run-row" aria-pressed={selectedId === run.runId}
                onClick={() => onSelect(run.runId)}>
                <span className="test-run-progress">
                  <span className={`test-run-state is-${run.state}`}>Execution: {run.state}{run.interrupted ? " · interrupted" : ""}</span>
                  {run.state === "running" && run.currentStage ? <span>Stage: {run.currentStage}</span> : null}
                  <TestRunDuration start={run.startedAt} end={run.endedAt} running={run.state === "running"} />
                </span>
                <strong>{run.command?.join(" ") || run.preset}{run.commandTruncated ? " … (truncated)" : ""}</strong>
                <span className="test-run-meta">
                  <span>Owner: {run.ownerSessionId ? names.get(run.ownerSessionId) ?? run.ownerSessionId : "not recorded"}</span>
                  {run.notifySessionId || run.notifyTo ? <span>Notify: {run.notifySessionId ? names.get(run.notifySessionId) ?? run.notifySessionId : run.notifyTo}</span> : null}
                  <TestRunUncertainty run={run} />
                </span>
                <span className="test-run-meta">
                  <span>{run.registrationState === "hostObserved" ? "Host observed"
                    : run.registrationState === "registrationPending" ? "Registration pending"
                    : run.registrationState === "registered" ? "Registered" : "Discovered"}</span>
                  <RunStart run={run} />
                  <span className="test-run-list-id" title={run.runId}>{run.runId}</span>
                </span>
                {run.failedObservationIds?.length || run.trackingDurability === "failed" ? <span className="test-run-warning">Tracking: {testRunTrackingLabel(run)}</span> : null}
                {run.restartWouldVoidEvidence ? <span className="test-run-warning">Evidence impact on restart: would void evidence</span> : null}
                {run.monitoringInterruptedAt ? <span className="test-run-warning">Monitoring interrupted: {run.monitoringInterruptedAt}</span> : null}
              </button>
            </div>
          </Fragment>;
        })}
      {spacer(window.after)}
    </div>
  </div>;
}
