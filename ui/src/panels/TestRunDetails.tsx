// Read-only details and bounded log tails. Requests are cancelled on selection
// change; a stale response cannot overwrite another run or a newer delta.
import { useContext, useEffect, useRef, useState, type ReactNode } from "react";
import { TestRunsContext } from "../test-runs-context";
import type { TestRunViewRevision } from "../test-run-overview";
import { copyTextToClipboard } from "../clipboard";
import { CheckIcon, CopyIcon } from "../message-card-icons";
import { readTestRun, readTestRunLog } from "../test-runs-api";
import { useStableEvent } from "./use-stable-event";
import { testRunStageLabel, testRunTrackingLabel, type TestRunSummary } from "../test-runs";

export function TestRunDuration({ start, end, running = false }: { start: string | null; end: string | null; running?: boolean }) {
  const ms = start && (end || running) ? (end ? Date.parse(end) : Date.now()) - Date.parse(start) : NaN;
  if (!Number.isFinite(ms) || ms < 0) return <span className="test-run-duration">duration unknown</span>;
  const seconds = Math.floor(ms / 1000);
  const minutes = Math.floor(seconds / 60);
  const duration = minutes >= 60 ? `${Math.floor(minutes / 60)}h ${minutes % 60}m`
    : minutes ? `${minutes}m ${seconds % 60}s` : `${seconds}s`;
  return <span className="test-run-duration" title={end ? "Duration" : "Elapsed at last update"}>
    {duration}{!end ? <span className="visually-hidden"> elapsed at last update</span> : null}
  </span>;
}

export function TestRunUncertainty({ run, restart = run }: { run: TestRunSummary; restart?: TestRunSummary }) {
  const hints = [];
  if (restart.restartWouldVoidEvidence == null) hints.push("Restart impact unknown");
  if (run.trackingDurability === "pending") hints.push("Save pending");
  if (run.trackingDurability == null || run.trackingDurability === "unconfirmed") hints.push("Save unconfirmed");
  return hints.length ? <span className="test-run-uncertainty">{hints.join(" · ")}</span> : null;
}

function RefreshButton({ target, busy, onRefresh }: {
  target: "details" | "log tail"; busy: boolean; onRefresh: () => void;
}) {
  return <button type="button" className="test-run-icon" aria-label={`Refresh ${target}`}
    title={busy ? `Refreshing ${target}…` : `Refresh ${target}`} aria-busy={busy} onClick={onRefresh}>
    <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeLinecap="round" strokeLinejoin="round"
      strokeWidth="1.5" aria-hidden="true" focusable="false">
      <path d="M13 6a5.4 5.4 0 1 0 .3 3M13 2.5V6H9.5" />
    </svg>
  </button>;
}

// Split panes and recorded-run previews write to the same clipboard.
let latestPathCopy = 0;

export function TestRunPath({ label, path, showFull = false }: {
  label: "Worktree" | "Run directory"; path: string; showFull?: boolean;
}) {
  const [notice, setNotice] = useState<"copied" | "failed" | null>(null);
  const disclosure = useRef<HTMLDetailsElement>(null);
  useEffect(() => {
    if (notice !== "copied") return;
    const timeout = window.setTimeout(() => setNotice(null), 1600);
    return () => window.clearTimeout(timeout);
  }, [notice]);
  const action = `Copy ${label.toLowerCase()}`;
  // Only abbreviate the preview. Preserve literal separators, spaces and shell
  // characters in the expanded text and in the clipboard.
  const tail = !showFull && path.length > 48 && path.match(/[\\/][^\\/]+[\\/][^\\/]+[\\/]?$/)?.[0];
  const literal = <code dir="ltr">{path}</code>;
  return <div className="test-run-path">
    <span>{label}</span>
    {tail && tail.length < path.length ? <details ref={disclosure}>
      <summary title={path} aria-label={`Full ${label.toLowerCase()} path …${tail}`}><code dir="ltr">…{tail}</code></summary>
      {literal}
    </details> : literal}
    <button type="button" className="test-run-icon" aria-label={action}
      title={notice === "copied" ? `${label} copied` : action} onClick={event => {
        // Clear the previous announcement and its timer even on repeat copies.
        setNotice(null);
        const attempt = ++latestPathCopy;
        const button = event.currentTarget;
        const isCurrent = () => attempt === latestPathCopy && button.isConnected;
        void copyTextToClipboard(path, isCurrent).then(() => {
          if (isCurrent()) setNotice("copied");
        }, () => {
          if (!isCurrent()) return;
          if (disclosure.current) disclosure.current.open = true;
          setNotice("failed");
        });
      }}>
      {notice === "copied" ? <CheckIcon /> : <CopyIcon />}
    </button>
    <span className="visually-hidden" aria-live="polite">{notice === "copied" ? `${label} copied` : ""}</span>
    {notice === "failed" ? <span role="alert">Copy failed. Select the path to copy it manually.</span> : null}
  </div>;
}

type RunSelection = { run: TestRunSummary; pageRevision?: number } | { runId: string; fallback?: ReactNode };

function trackingFailed(run: TestRunSummary) {
  return !!run.failedObservationIds?.length || run.trackingDurability === "failed";
}

function detailSources(run: TestRunSummary, server: string | undefined, history?: TestRunSummary) {
  return {
    server, history, failure: history?.state === "failed" ? history : undefined,
    restart: run, tracking: run, interruptedAt: run.monitoringInterruptedAt,
  };
}

// A page can add new warnings to the selected detail. Only another exact
// response can clear them, even when filtering removes the row altogether.
function applyRowChanges(retained: ReturnType<typeof detailSources>, previous: TestRunSummary | undefined, row: TestRunSummary) {
  const sources = { ...retained };
  if ((!previous || row.restartWouldVoidEvidence !== previous.restartWouldVoidEvidence)
    && !sources.restart.restartWouldVoidEvidence && row.restartWouldVoidEvidence !== false) {
    sources.restart = row;
  }
  const trackingChanged = !previous || row.trackingDurability !== previous.trackingDurability
    || row.failedObservationIds?.length !== previous.failedObservationIds?.length;
  if (trackingChanged && (trackingFailed(row) || (!trackingFailed(sources.tracking) && row.trackingDurability !== "durable"))) {
    sources.tracking = row;
  }
  // Keep the latest non-running observation separately from the last failure.
  // An incomplete page cannot erase a diagnostic or reopen a completed run.
  const changed = row.state !== previous?.state || row.interrupted !== previous?.interrupted || row.error !== previous?.error;
  if (changed && row.state !== "running") {
    sources.history = row;
    if (row.state === "failed" && (row.error || !sources.failure)) sources.failure = row;
  }
  if (row.monitoringInterruptedAt !== previous?.monitoringInterruptedAt) {
    sources.interruptedAt ??= row.monitoringInterruptedAt;
  }
  return sources;
}

export function TestRunDetails(props: RunSelection & { names: ReadonlyMap<string, string> }) {
  const { viewRevision } = useContext(TestRunsContext);
  const requestedId = "run" in props ? props.run.runId : props.runId;
  const liveRun = "run" in props ? props.run : undefined;
  const pageRevision = "run" in props ? props.pageRevision : undefined;
  // The detail stays selected by ID when a filter drops its row, even if the
  // first exact read fails. Keep the last page observation for that run.
  const server = viewRevision?.serverInstanceId;
  const [row, setRow] = useState(() => ({
    run: liveRun, revision: pageRevision, server, sources: liveRun && detailSources(liveRun, server, liveRun),
  }));
  // Revisions belong to one server instance. Keep the previous evidence until
  // an exact read succeeds, even if a replacement server has no matching row.
  const sameServer = row.server === server;
  const olderPage = sameServer && row.revision !== undefined && pageRevision !== undefined && pageRevision < row.revision;
  if (liveRun && !olderPage && (!sameServer || row.run !== liveRun || row.revision !== pageRevision)) {
    const sources = row.sources ? applyRowChanges(row.sources, sameServer ? row.run : undefined, liveRun)
      : detailSources(liveRun, server, liveRun);
    setRow({ run: liveRun, revision: pageRevision, server, sources });
  }
  const selectedRow = useStableEvent(() => sameServer ? row.run : undefined);
  const detailSource = viewRevision ? undefined : liveRun;
  const [reload, setReload] = useState(0);
  const [result, setResult] = useState<{
    requestedId: string; source?: TestRunSummary; revision?: TestRunViewRevision; reload: number;
    snapshot?: {
      data: Awaited<ReturnType<typeof readTestRun>>;
      sources: ReturnType<typeof detailSources>;
      revision?: TestRunViewRevision;
      row?: TestRunSummary;
      rowServer?: string;
    };
    error?: string;
  } | null>(null);
  const [stageName, setStageName] = useState<string | null>(null);
  useEffect(() => {
    const controller = new AbortController();
    const rowAtRead = selectedRow();
    void readTestRun(requestedId, controller.signal).then(data => {
      if (!controller.signal.aborted) setResult({
        requestedId, source: detailSource, revision: viewRevision, reload,
        snapshot: {
          data, sources: detailSources(data.run, server), revision: viewRevision, row: rowAtRead, rowServer: server,
        },
      });
    }, error => {
      if (!controller.signal.aborted) setResult(previous => ({
        requestedId, source: detailSource, revision: viewRevision, reload,
        // A failed refresh is not evidence that the previously loaded detail
        // disappeared. Keep it visible, explicitly stale, for this run only.
        snapshot: previous?.requestedId === requestedId ? previous.snapshot : undefined,
        error: String(error instanceof Error ? error.message : error),
      }));
    });
    return () => controller.abort();
  }, [requestedId, detailSource, viewRevision, reload, selectedRow, server]);
  const current = result?.requestedId === requestedId && result.source === detailSource && result.revision === viewRevision && result.reload === reload ? result : null;
  const snapshot = result?.requestedId === requestedId ? result.snapshot : undefined;
  const detail = snapshot?.data.detail;
  const unreadableAfterExit = detail?.resultsUnreadableAfterExit === true;
  const latest = current && !current.error;
  // A late page can predate the exact response or be ahead of the live stream.
  // Use its server revision, even before the next invalidation reaches us.
  // The first row after a server change can repeat a previously cleared warning.
  const previousRow = snapshot?.rowServer === server ? snapshot?.row : undefined;
  if (result && snapshot && sameServer && row.run && row.run !== previousRow) {
    const baseline = snapshot.revision && snapshot.revision.serverInstanceId === server && row.revision !== undefined
      ? row.revision <= snapshot.revision.revision : latest;
    const sources = baseline ? snapshot.sources : applyRowChanges(snapshot.sources, previousRow, row.run);
    setResult({ ...result, snapshot: { ...snapshot, row: row.run, rowServer: server, sources } });
  }
  // A retained history page may predate the exact response. Keep paths and
  // evidence together with their detail until the replacement read succeeds.
  const run = snapshot?.data.run ?? row.run;
  const firstFailure = detail?.stages.find(stage => stage.state === "failed");
  if (!run) return <>{"runId" in props ? props.fallback : null}<section className="test-run-details" aria-label={`Run details ${requestedId}`}>
    <h3>{requestedId}</h3>
    {current?.error ? <p role="alert">{current.error}</p> : <p role="status">Loading details…</p>}
    <RefreshButton target="details" busy={!current} onRefresh={() => setReload(value => value + 1)} />
  </section></>;
  const { history, failure, restart, tracking, interruptedAt, server: sourceServer } =
    snapshot?.sources ?? row.sources ?? detailSources(run, server);
  // Preserve the exact verdict, exit code and stages together. Missing evidence
  // can still invalidate a cached running state while the refresh is unavailable.
  const execution = !unreadableAfterExit && run.state === "running" && history?.state === "unknown" ? history : run;
  return <section className="test-run-details" aria-label={`Run details ${run.runId}`}>
    <div className="test-run-heading">
      <h3 title={run.runId}>{run.runId}</h3>
      <RefreshButton target="details" busy={!current} onRefresh={() => setReload(value => value + 1)} />
    </div>
    <div className="test-run-meta">
      <p>Execution: {execution.state}{execution.interrupted ? " (interrupted)" : ""} · Exit: {execution.exitCode ?? "not recorded"}</p>
      <TestRunUncertainty run={tracking} restart={restart} />
    </div>
    {sourceServer !== server ? <p className="test-run-warning">Showing previous evidence until this server confirms the details.</p> : null}
    {history && history.state !== execution.state ? <p className="test-run-warning">
      History reports {history.state}. Refresh details to check the result.
    </p> : null}
    {failure && history?.state !== "failed" && execution.state !== "failed" ?
      <p className="test-run-warning">Earlier history reported a failed run.</p> : null}
    {history?.error && history.error !== execution.error ? <p role="alert">{history.error}</p> : null}
    {failure?.error && failure.error !== execution.error && failure.error !== history?.error ? <p role="alert">{failure.error}</p> : null}
    {execution.state === "unknown" && !unreadableAfterExit ? <p>Terminal evidence is missing. Unknown does not mean passed or safely finished.</p> : null}
    {execution.error ? <p role="alert">{execution.error}</p> : null}
    {trackingFailed(tracking) ? <p className="test-run-warning">Tracking: {testRunTrackingLabel(tracking)}</p> : null}
    {restart.restartWouldVoidEvidence ? <p className="test-run-warning">Restart evidence impact: would void evidence. {restart.restartEvidenceReason}</p> : null}
    {interruptedAt ? <p className="test-run-warning">Monitoring interrupted at {interruptedAt}.</p> : null}
    <div className="test-run-paths">
      {run.runDir ? <TestRunPath key={`dir:${run.runDir}`} label="Run directory" path={run.runDir} />
        : <p>No launcher artifact directory was reported.</p>}
      {run.worktree ? <TestRunPath key={`tree:${run.worktree}`} label="Worktree" path={run.worktree} />
        : <p>Worktree not recorded</p>}
    </div>
    {!current ? <span role="status" className={detail ? "visually-hidden" : undefined}>
      {detail ? "Refreshing details… Showing the previous detail snapshot." : "Loading details…"}
    </span> : null}
    {result?.requestedId === requestedId && result.error ? <p role="alert">{result.error}{detail ? " Showing the previous detail snapshot; it may be stale." : ""}</p> : null}
    {unreadableAfterExit ? <p role="alert">{!latest ? "Previous detail: " : ""}{detail?.limitations}</p> : detail ? <>
      {firstFailure ? <section aria-label="First failing stage"><h4>First failure: {firstFailure.name}</h4>
        <p>{firstFailure.error}</p><pre>{firstFailure.diagnostics?.text || "No extracted diagnostics. Inspect the stage log."}</pre>
        {firstFailure.diagnostics?.truncated ? <p>Diagnostics truncated; full output remains in the run directory.</p> : null}
      </section> : null}
      <div className="test-run-table-scroll"><table><caption>Stages</caption><thead><tr><th>Stage</th><th>State</th><th>Exit</th><th>Duration</th><th>Log</th></tr></thead><tbody>
        {detail.stages.map(stage => <tr key={stage.name}><th scope="row">{stage.name}</th><td>{testRunStageLabel(execution, stage)}</td>
          <td>{stage.exitCode ?? "—"}</td><td><TestRunDuration start={stage.startedAt} end={stage.endedAt} running={execution.state === "running" && stage.state === "running"} /></td>
          <td><button type="button" disabled={!stage.log} aria-label={`View ${stage.name} log`}
            aria-pressed={stage.name === stageName} onClick={() => setStageName(stage.name)}>View</button></td>
        </tr>)}
      </tbody></table></div>
      <details><summary>Commands and preflight</summary>
        {detail.stages.map(stage => <section key={stage.name}><h4>{stage.name}</h4><pre>{stage.command?.join(" ") ?? "Command not recorded"}</pre><p>Cwd: {stage.cwd ?? "not recorded"}</p><p>Log: {stage.log ?? "not available"}</p>
          {stage.error ? <p>{stage.error}</p> : null}{stage.diagnostics ? <pre>{stage.diagnostics.text}{stage.diagnostics.truncated ? "\n[diagnostics truncated]" : ""}</pre> : null}
        </section>)}
        {detail.preflight.map((check, index) => <section key={`${index}:${check.name}`}><h4>{check.name}</h4><p>Exit: {check.exitCode ?? "not recorded"}</p><pre>{check.command?.join(" ")}</pre><p>Log: {check.log ?? "not available"}</p>
          {check.diagnostics ? <pre>{check.diagnostics.text}{check.diagnostics.truncated ? "\n[diagnostics truncated]" : ""}</pre> : null}
        </section>)}
      </details>
      {detail.sourceComparison ? <details><summary>Source input: {detail.sourceComparison}</summary>
        <p>Boundary comparison only; this does not establish host check credit.</p>
        <dl><dt>Admitted</dt><dd><pre>{JSON.stringify(detail.sourceId ?? null, null, 2)}</pre></dd>
          <dt>Before</dt><dd><pre>{JSON.stringify(detail.sourceIdBefore ?? null, null, 2)}</pre></dd>
          <dt>After</dt><dd><pre>{JSON.stringify(detail.sourceIdAfter ?? null, null, 2)}</pre></dd></dl>
      </details> : detail.expectedFingerprint || detail.before || detail.after ? <details><summary>Historical fingerprint</summary><dl>
        <dt>Expected</dt><dd>{detail.expectedFingerprint ?? "not recorded"}</dd>
        <dt>Before</dt><dd>{detail.before ?? "not recorded"}</dd><dt>After</dt><dd>{detail.after ?? "not recorded"}</dd>
      </dl></details> : <p>Source input not recorded.</p>}
      {detail.limitations ? <p>{detail.limitations}</p> : null}
    </> : null}
    <details className="test-run-tracking">
      <summary>Tracking and verification</summary>
      {!trackingFailed(tracking) ? <p>Tracking: {testRunTrackingLabel(tracking)}</p> : null}
      <p>Execution results alone do not confirm verification.</p>
      {run.verificationRecordIds?.length ? <p>Verification records: {run.verificationRecordIds.join(", ")}</p> : null}
      {!restart.restartWouldVoidEvidence ? <p>Restart evidence impact: {restart.restartWouldVoidEvidence === false ? "no pending evidence" : "unknown"}. {restart.restartEvidenceReason ?? "Exact verification correlation is unavailable."}</p> : null}
      <p>Owner: {run.ownerSessionId ? props.names.get(run.ownerSessionId) ?? run.ownerSessionId : "not recorded"}</p>
      <p>Notify: {run.notifySessionId ? props.names.get(run.notifySessionId) ?? run.notifySessionId : run.notifyTo ?? "none"}</p>
      <p>{run.startTimeOrigin === "hostCommandStart" ? "Command start observed" : "Started"}: {run.startedAt ?? "not recorded"}</p>
      {run.endedAt ? <p>Ended: {run.endedAt}</p> : null}
      <p>Observed through: {run.trackingProvenances?.join(", ") ?? "discovery"}</p>
      <p>Creator PID: {run.creatorPid ?? "unknown"} · Runner PID: {run.runnerPid ?? "unknown"}</p>
      {run.plannedStageNames?.length ? <p>Planned stages: {run.plannedStageNames.join(", ")}. Actual progress comes from the result artifact.</p> : null}
      {run.artifactLocations?.map(path => <p key={path}>Declared result file: <code>{path}</code></p>)}
    </details>
    {stageName ? <TestRunLog key={`${run.runId}:${stageName}`} runId={run.runId} stage={stageName}
      server={server} unreadableAfterExit={unreadableAfterExit} /> : null}
  </section>;
}

function TestRunLog({ runId, stage, server, unreadableAfterExit }: {
  runId: string; stage: string; server?: string; unreadableAfterExit: boolean;
}) {
  // Opening the log or explicitly refreshing it starts a request. A server
  // change alone only marks the retained tail as stale.
  const [request, setRequest] = useState({ server });
  const [result, setResult] = useState<{
    request: typeof request; data?: Awaited<ReturnType<typeof readTestRunLog>>; dataServer?: string; error?: string;
  } | null>(null);
  useEffect(() => {
    const controller = new AbortController();
    void readTestRunLog(runId, stage, controller.signal).then(data => {
      if (!controller.signal.aborted) setResult({ request, data, dataServer: request.server });
    }, error => {
      if (!controller.signal.aborted) setResult(previous => ({
        request, data: previous?.data, dataServer: previous?.dataServer, error: String(error instanceof Error ? error.message : error),
      }));
    });
    return () => controller.abort();
  }, [runId, stage, request]);
  // The parent keys this component by run and stage. Refresh only replaces
  // this tail after a successful read, preserving the reader's scroll node.
  const busy = result?.request !== request;
  const data = result?.data;
  return <section className="test-run-log" aria-label={`${stage} log tail`}>
    <div className="test-run-heading">
      <h4>{stage} log · last 64 KiB</h4>
      {data ? <span>{data.size} bytes total{data.truncated ? " · truncated tail" : ""}</span> : null}
      <RefreshButton target="log tail" busy={busy} onRefresh={() => setRequest({ server })} />
    </div>
    {busy ? <span role="status" className={data ? "visually-hidden" : undefined}>{data ? "Refreshing log…" : "Loading log…"}</span> : null}
    {data && result.dataServer !== server ? <p className="test-run-warning">Log from a previous server. Refresh the log to update it.</p>
      : data && unreadableAfterExit ? <p className="test-run-warning">Showing the retained log while results are unavailable.</p> : null}
    {result?.error ? <p role="alert">{result.error}{data ? " Showing the previous log tail." : ""}</p> : null}
    {data ? <pre>{data.text || "Log is empty."}</pre> : null}
  </section>;
}
