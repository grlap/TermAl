import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import * as api from "../test-runs-api";
import { TestRunsProvider } from "../test-runs-context";
import { makeTestRun, makeTestRunDetail, makeTestRunOverview } from "../test-runs-fixtures";
import { TestRunsPanel } from "./TestRunsPanel";

vi.mock("../test-runs-api", () => ({ readTestRuns: vi.fn(), readTestRun: vi.fn(), readTestRunLog: vi.fn() }));
afterEach(() => { cleanup(); vi.resetAllMocks(); });
beforeEach(() => {
  vi.mocked(api.readTestRun).mockImplementation(async runId => ({ run: makeTestRun({ runId }), detail: makeTestRunDetail() }));
});
const revision = (version: number) => ({ serverInstanceId: "server", revision: version, version });
const page = (version: number, runs = [makeTestRun()]): api.TestRunPage => ({ runs, limit: 100, nextCursor: null,
  revision: version, serverInstanceId: "server" });
function view(version: number, initialRun?: { runId: string; runDir: string }, initialSessionId: string | null = null, serverInstanceId = "server") {
  return <TestRunsProvider runs={[]} snapshotReady overview={makeTestRunOverview({ version, total: 257, running: 257, needsAttention: 257 })}
    viewRevision={{ ...revision(version), serverInstanceId }} open={vi.fn()}>
    <TestRunsPanel projects={[
      { id: "project-a", name: "Project A", rootPath: "C:/a" },
    ]} sessions={[{ id: "session-owner", name: "Owner", emoji: "", agent: "Codex", workdir: "C:/fixture",
      model: "fixture", status: "idle", preview: "", messages: [] }]} initialRun={initialRun} initialSessionId={initialSessionId} />
  </TestRunsProvider>;
}

it("opens on Active and can switch to History and Needs attention", async () => {
  const active = makeTestRun({ runId: "active-run" });
  const passed = makeTestRun({ runId: "passed-run", state: "passed", exitCode: 0 });
  const failed = makeTestRun({ runId: "failed-run", state: "failed", exitCode: 1 });
  vi.mocked(api.readTestRuns).mockImplementation(async (_project, _signal, _after, filters) => {
    switch (filters?.view) {
      case "active": return page(1, [active]);
      case "attention": return page(1, [failed]);
      default: return page(1, [active, passed, failed]);
    }
  });
  render(view(1));
  const selector = screen.getByRole("combobox", { name: "View" });
  const list = within(screen.getByLabelText("Discovered runs"));
  expect(await list.findByRole("button", { name: /active-run/ })).toBeInTheDocument();
  expect(selector).toHaveValue("active");
  expect(list.getAllByRole("button")).toHaveLength(1);

  fireEvent.change(selector, { target: { value: "history" } });
  expect(await list.findByRole("button", { name: /passed-run/ })).toBeInTheDocument();
  expect(list.getAllByRole("button")).toHaveLength(3);

  fireEvent.change(selector, { target: { value: "attention" } });
  expect(await list.findByRole("button", { name: /failed-run/ })).toBeInTheDocument();
  expect(list.getAllByRole("button")).toHaveLength(1);
});

it("opens the finished run from a transcript card outside the Active list", async () => {
  const finished = makeTestRun({ runId: "finished-run", state: "passed", exitCode: 0 });
  vi.mocked(api.readTestRuns).mockImplementation(async (_project, _signal, _after, filters) =>
    filters?.view === "active" ? page(1) : page(1, [makeTestRun(), finished]));
  const read = vi.mocked(api.readTestRun).mockResolvedValue({ run: finished,
    detail: makeTestRunDetail({ limitations: "Retained transcript run details" }) });
  render(view(1, { runId: finished.runId, runDir: finished.runDir }));
  const list = within(screen.getByLabelText("Discovered runs"));
  expect(await list.findByRole("button", { name: /test-one/ })).toBeInTheDocument();
  expect(list.queryByRole("button", { name: /finished-run/ })).not.toBeInTheDocument();
  const details = within(screen.getByLabelText("Run details finished-run"));
  expect(await details.findByText("Retained transcript run details")).toBeInTheDocument();
  expect(details.getByText(/Execution: passed/)).toBeInTheDocument();
  expect(read).toHaveBeenCalledWith(finished.runId, expect.any(AbortSignal));
});

it("waits for its first page even when the aggregate snapshot is ready", async () => {
  let resolve!: (value: api.TestRunPage) => void;
  vi.mocked(api.readTestRuns).mockImplementationOnce(() => new Promise(done => { resolve = done; }));
  render(view(1));
  expect(screen.getByRole("status")).toHaveTextContent("Loading test-run history…");
  expect(screen.getByText("Waiting for the test-run index…")).toBeInTheDocument();
  expect(screen.queryByText("No test runs match these filters.")).not.toBeInTheDocument();
  await act(async () => resolve(page(1, [])));
  expect(screen.getByText("No test runs match these filters.")).toBeInTheDocument();
  expect(screen.queryByRole("status")).not.toBeInTheDocument();
});

it.each([false, true])("keeps a settled page during revision refresh without a loading line (empty: %s)", async empty => {
  let resolve!: (value: api.TestRunPage) => void;
  const runs = empty ? [] : [makeTestRun()];
  const read = vi.mocked(api.readTestRuns).mockResolvedValueOnce(page(1, runs))
    .mockImplementationOnce(() => new Promise(done => { resolve = done; }));
  const rendered = render(view(1));
  const content = empty ? await screen.findByText("No test runs match these filters.")
    : await screen.findByRole("button", { name: /test-one/ });
  rendered.rerender(view(2));
  await waitFor(() => expect(read).toHaveBeenCalledTimes(2));
  expect(content).toBeInTheDocument();
  expect(screen.queryByRole("status")).not.toBeInTheDocument();
  expect(screen.queryByText("Waiting for the test-run index…")).not.toBeInTheDocument();
  await act(async () => resolve(page(2, runs)));
  expect(content).toBeInTheDocument();
  expect(screen.queryByRole("status")).not.toBeInTheDocument();
  expect(read).toHaveBeenCalledTimes(2);
});

it("keeps the initial error and retry loading state readable before an empty first page", async () => {
  let resolve!: (value: api.TestRunPage) => void;
  const read = vi.mocked(api.readTestRuns).mockRejectedValueOnce(new Error("History unavailable"))
    .mockImplementationOnce(() => new Promise(done => { resolve = done; }));
  render(view(1));
  expect(await screen.findByRole("alert")).toHaveTextContent("History unavailable");
  expect(screen.queryByRole("status")).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Retry history" }));
  expect(screen.getByRole("status")).toHaveTextContent("Loading test-run history…");
  await act(async () => resolve(page(1, [])));
  expect(screen.getByText("No test runs match these filters.")).toBeInTheDocument();
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  expect(screen.queryByRole("status")).not.toBeInTheDocument();
  expect(read).toHaveBeenCalledTimes(2);
});

it("keeps loaded rows visible with a refresh error and during its explicit retry", async () => {
  let resolve!: (value: api.TestRunPage) => void;
  const read = vi.mocked(api.readTestRuns).mockResolvedValueOnce(page(1))
    .mockRejectedValueOnce(new Error("Refresh unavailable"))
    .mockImplementationOnce(() => new Promise(done => { resolve = done; }));
  const rendered = render(view(1));
  const row = await screen.findByRole("button", { name: /test-one/ });
  rendered.rerender(view(2));
  expect(await screen.findByRole("alert")).toHaveTextContent("Refresh unavailable");
  expect(row).toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "Retry history" }));
  expect(row).toBeInTheDocument();
  expect(screen.queryByRole("status")).not.toBeInTheDocument();
  await act(async () => resolve(page(2)));
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  expect(row).toBeInTheDocument();
  expect(read).toHaveBeenCalledTimes(3);
});

it("shows revision refresh progress on the existing control and keeps the open log", async () => {
  const run = makeTestRun();
  vi.mocked(api.readTestRuns).mockResolvedValueOnce(page(1)).mockResolvedValueOnce(page(2));
  vi.mocked(api.readTestRunLog).mockResolvedValueOnce({ text: "building", size: 8, truncated: false });
  const rendered = render(view(1));
  fireEvent.click(await screen.findByRole("button", { name: /test-one/ }));
  fireEvent.click(await screen.findByRole("button", { name: "View rust-tests log" }));
  const log = await screen.findByText("building");
  const refresh = screen.getByRole("button", { name: "Refresh details" });
  let finish!: (data: Awaited<ReturnType<typeof api.readTestRun>>) => void;
  vi.mocked(api.readTestRun).mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
  await act(async () => rendered.rerender(view(2)));
  expect(refresh).toHaveAttribute("aria-busy", "true");
  expect(screen.getByText("building")).toBe(log);
  await act(async () => finish({ run, detail: makeTestRunDetail() }));
  expect(refresh).toHaveAttribute("aria-busy", "false");
  expect(screen.getByText("building")).toBe(log);
  expect(api.readTestRunLog).toHaveBeenCalledTimes(1);
});

it("retains the open log across unreadable results and recovery without reading it again", async () => {
  const other = makeTestRun({ runId: "test-two" });
  vi.mocked(api.readTestRuns).mockResolvedValueOnce(page(1)).mockResolvedValueOnce(page(2, [])).mockResolvedValueOnce(page(3, [other]));
  const detail = makeTestRunDetail();
  detail.stages = [{ ...detail.stages[0], state: "passed", exitCode: 0 }];
  vi.mocked(api.readTestRun).mockResolvedValueOnce({ run: makeTestRun(), detail: makeTestRunDetail() }).mockResolvedValueOnce({
    run: makeTestRun({ state: "unknown" }),
    detail: makeTestRunDetail({ resultsUnreadableAfterExit: true, limitations: "Worker ended", stages: [] }),
  }).mockResolvedValueOnce({ run: makeTestRun({ state: "passed", exitCode: 0 }), detail });
  const read = vi.mocked(api.readTestRunLog).mockResolvedValueOnce({ text: "old tail", size: 8, truncated: false })
    .mockResolvedValueOnce({ text: "new tail", size: 8, truncated: false });
  const rendered = render(view(1));
  fireEvent.click(await screen.findByRole("button", { name: /test-one/ }));
  fireEvent.click(await screen.findByRole("button", { name: "View rust-tests log" }));
  const log = await screen.findByText("old tail");
  log.scrollTop = 17;
  await act(async () => rendered.rerender(view(2)));
  expect(screen.getByRole("alert")).toHaveTextContent("Worker ended");
  expect(screen.getByText("old tail")).toBe(log);
  expect(log.scrollTop).toBe(17);
  expect(within(screen.getByLabelText("rust-tests log tail")).getByText(/retained log/i)).toBeVisible();
  await act(async () => rendered.rerender(view(3)));
  expect(screen.getByText("Execution: passed · Exit: 0")).toBeVisible();
  expect(screen.queryByText(/retained log/i)).toBeNull();
  expect(screen.getByText("old tail")).toBe(log);
  expect(log.scrollTop).toBe(17);
  expect(read).toHaveBeenCalledTimes(1);
  await act(async () => fireEvent.click(screen.getByRole("button", { name: "Refresh log tail" })));
  expect(screen.getByText("new tail")).toBe(log);
  await act(async () => fireEvent.click(screen.getByRole("button", { name: /test-two/ })));
  expect(screen.getByLabelText("Run details test-two")).toBeVisible();
  expect(screen.queryByLabelText("rust-tests log tail")).toBeNull();
  expect(read).toHaveBeenCalledTimes(2);
});

it("marks the previous server's log until a manual refresh succeeds, independently of details", async () => {
  vi.mocked(api.readTestRuns).mockResolvedValueOnce(page(3)).mockResolvedValueOnce({ ...page(1), serverInstanceId: "next" });
  const read = vi.mocked(api.readTestRunLog).mockResolvedValueOnce({ text: "old tail", size: 8, truncated: false })
    .mockRejectedValueOnce(new Error("Log unavailable")).mockResolvedValueOnce({ text: "new tail", size: 8, truncated: false });
  const rendered = render(view(3));
  fireEvent.click(await screen.findByRole("button", { name: /test-one/ }));
  fireEvent.click(await screen.findByRole("button", { name: "View rust-tests log" }));
  const log = await screen.findByText("old tail");
  log.scrollTop = 17;
  const tail = within(screen.getByLabelText("rust-tests log tail"));
  await act(async () => rendered.rerender(view(1, undefined, null, "next")));
  expect(screen.queryByText(/previous evidence/)).toBeNull();
  expect(read).toHaveBeenCalledTimes(1);
  expect(tail.getByText(/previous server/i)).toBeVisible();
  const refresh = tail.getByRole("button", { name: "Refresh log tail" });
  await act(async () => fireEvent.click(refresh));
  expect(tail.getByRole("alert")).toHaveTextContent("Log unavailable");
  expect(tail.getByText(/previous server/i)).toBeVisible();
  expect(tail.getByText("old tail")).toBe(log);
  expect(log.scrollTop).toBe(17);
  await act(async () => fireEvent.click(refresh));
  expect(tail.getByText("new tail")).toBe(log);
  expect(tail.queryByText(/previous server/i)).toBeNull();
  expect(read).toHaveBeenCalledTimes(3);
});

it("treats identical warnings from a new server as fresh observations after a previous exact pass", async () => {
  const failed = makeTestRun({ state: "failed", error: "Build failed", restartWouldVoidEvidence: true, restartEvidenceReason: "Unsaved result" });
  const passed = makeTestRun({ state: "passed", exitCode: 0, restartWouldVoidEvidence: false });
  const detail = makeTestRunDetail();
  detail.stages = [{ ...detail.stages[0], state: "passed", exitCode: 0 }];
  vi.mocked(api.readTestRuns).mockResolvedValueOnce(page(3, [])).mockResolvedValueOnce(page(3, [failed]))
    .mockResolvedValueOnce({ ...page(1, [{ ...failed }]), serverInstanceId: "next" });
  vi.mocked(api.readTestRun).mockResolvedValueOnce({ run: passed, detail }).mockRejectedValueOnce(new Error("Refresh failed"))
    .mockResolvedValueOnce({ run: passed, detail });
  const rendered = render(view(3));
  await act(async () => fireEvent.change(screen.getByLabelText("View"), { target: { value: "history" } }));
  fireEvent.click(await screen.findByRole("button", { name: /test-one/ }));
  const table = await screen.findByRole("table");
  const details = within(screen.getByLabelText("Run details test-one"));
  expect(details.queryByText(/Build failed|Unsaved result/)).toBeNull();
  await act(async () => rendered.rerender(view(1, undefined, null, "next")));
  expect(details.getByText(/Refresh failed/)).toBeVisible();
  expect(details.getByText(/History reports failed/)).toBeVisible();
  expect(details.getByText("Build failed")).toBeVisible();
  expect(details.getByText(/Unsaved result/)).toBeVisible();
  expect(details.getByText("Execution: passed · Exit: 0")).toBeVisible();
  expect(details.getByRole("table")).toBe(table);
  await act(async () => fireEvent.click(details.getByRole("button", { name: "Refresh details" })));
  expect(details.queryByText(/Build failed|Unsaved result|previous evidence/)).toBeNull();
});

it("retains a newer exact restart warning and path while a stale page is shown", async () => {
  const old = makeTestRun({ restartWouldVoidEvidence: false, runDir: "C:/old" });
  const run = { ...old, restartWouldVoidEvidence: true, restartEvidenceReason: "Verification pending", runDir: "C:/current" };
  vi.mocked(api.readTestRuns).mockResolvedValueOnce(page(1, [old])).mockRejectedValueOnce(new Error("Page unavailable"));
  let fail!: (error: Error) => void;
  vi.mocked(api.readTestRun).mockResolvedValueOnce({ run, detail: makeTestRunDetail() })
    .mockImplementationOnce(() => new Promise((_, reject) => { fail = reject; }));
  const rendered = render(view(1));
  fireEvent.click(await screen.findByRole("button", { name: /test-one/ }));
  const warning = await screen.findByText(/Verification pending/);
  const details = screen.getByLabelText("Run details test-one");
  fireEvent.click(within(details).getByText("Tracking and verification"));
  const table = within(details).getByRole("table");
  await act(async () => rendered.rerender(view(2)));
  expect(warning).toBeVisible();
  expect(details).not.toHaveTextContent("no pending evidence");
  expect(within(details).getByText(run.runDir)).toBeVisible();
  expect(within(details).getByRole("table")).toBe(table);
  await act(async () => fail(new Error("Detail unavailable")));
  expect(warning).toBeVisible();
  expect(details).not.toHaveTextContent("no pending evidence");
  expect(within(details).getByRole("alert")).toHaveTextContent("Detail unavailable");
});

it("does not replay an unchanged page warning while refreshing an exact result that cleared it", async () => {
  const old = makeTestRun({ restartWouldVoidEvidence: true, restartEvidenceReason: "Previous risk" });
  const run = makeTestRun({ state: "unknown", restartWouldVoidEvidence: false });
  vi.mocked(api.readTestRuns).mockResolvedValueOnce(page(1, [old])).mockResolvedValueOnce(page(2, [{ ...old }]));
  let finish!: (result: Awaited<ReturnType<typeof api.readTestRun>>) => void;
  const exact = { run, detail: makeTestRunDetail() };
  vi.mocked(api.readTestRun).mockResolvedValueOnce(exact).mockImplementationOnce(() => new Promise(done => { finish = done; }));
  const rendered = render(view(1));
  const row = await screen.findByRole("button", { name: /test-one/ });
  await act(async () => fireEvent.click(row));
  const details = screen.getByLabelText("Run details test-one");
  await act(async () => rendered.rerender(view(2)));
  expect(details).not.toHaveTextContent("Previous risk");
  expect(details).toHaveTextContent("Execution: unknown");
  await act(async () => finish(exact));
  expect(details).not.toHaveTextContent("Previous risk");
});

it("shows a new warning and incomplete execution if the page refresh succeeds but detail fails", async () => {
  const previous = makeTestRun({ state: "running", restartWouldVoidEvidence: false });
  const changed = makeTestRun({ state: "unknown", restartWouldVoidEvidence: true, restartEvidenceReason: "Pending save",
    trackingDurability: "failed", monitoringInterruptedAt: "2026-09-25T12:05:00.000Z" });
  vi.mocked(api.readTestRuns).mockResolvedValueOnce(page(1, [previous])).mockResolvedValueOnce(page(2, [changed]));
  vi.mocked(api.readTestRun).mockResolvedValueOnce({ run: previous, detail: makeTestRunDetail() })
    .mockRejectedValueOnce(new Error("Failed to refresh"));
  const rendered = render(view(1));
  const row = await screen.findByRole("button", { name: /test-one/ });
  await act(async () => fireEvent.click(row));
  const details = screen.getByLabelText("Run details test-one");
  await act(async () => rendered.rerender(view(2)));
  expect(within(details).getByText(/Pending save/)).toBeVisible();
  expect(within(details).getByText(/Tracking: discovered · failed/)).toBeVisible();
  expect(within(details).getByText(/Monitoring interrupted/)).toBeVisible();
  expect(details).not.toHaveTextContent("no pending evidence");
  expect(details).toHaveTextContent("Execution: unknown");
  expect(within(details).getByRole("alert")).toHaveTextContent("previous detail snapshot");
});

it.each(["same", "replacement", "empty replacement"])("keeps warnings until the first successful detail read on the %s server", async server => {
  const risk = makeTestRun({ restartWouldVoidEvidence: true, restartEvidenceReason: "Unsaved result", trackingDurability: "failed" });
  const saved = makeTestRun({ restartWouldVoidEvidence: false, trackingDurability: "durable" });
  const updated = server === "same" ? page(4, [saved])
    : { ...page(1, server === "replacement" ? [saved] : []), serverInstanceId: "next" };
  vi.mocked(api.readTestRuns).mockResolvedValueOnce(page(3, [risk])).mockResolvedValueOnce(updated);
  let rejectRefresh!: (error: Error) => void;
  vi.mocked(api.readTestRun).mockRejectedValueOnce(new Error("Initial read failed"))
    .mockImplementationOnce(() => new Promise((_, reject) => { rejectRefresh = reject; }))
    .mockResolvedValueOnce({ run: saved, detail: makeTestRunDetail() });
  const rendered = render(view(3));
  fireEvent.click(await screen.findByRole("button", { name: /test-one/ }));
  const details = within(screen.getByLabelText("Run details test-one"));
  expect(await details.findByRole("alert")).toHaveTextContent("Initial read failed");
  const expectWarnings = () => {
    expect(details.getByText(/Unsaved result/)).toBeVisible();
    expect(details.getByText(/Tracking: discovered · failed/)).toBeVisible();
    expect(details.queryByText(/no pending evidence/)).toBeNull();
  };
  await act(async () => rendered.rerender(server === "same" ? view(4) : view(1, undefined, null, "next")));
  if (server === "empty replacement") expect(screen.queryByRole("button", { name: /test-one/ })).toBeNull();
  else expect(screen.getByRole("button", { name: /test-one/ })).not.toHaveTextContent("would void evidence");
  expectWarnings();
  if (server !== "same") expect(details.getByText(/previous evidence/)).toBeVisible();
  await act(async () => rejectRefresh(new Error("Refresh failed")));
  expect(details.getByRole("alert")).toHaveTextContent("Refresh failed");
  expectWarnings();
  await act(async () => fireEvent.click(details.getByRole("button", { name: "Refresh details" })));
  expect(details.queryByText(/Unsaved result|Tracking: discovered · failed|previous evidence/)).toBeNull();
  expect(details.getByText(/no pending evidence/)).toBeInTheDocument();
});

it.each([
  { exact: "passed", history: "failed", viaUnknown: true },
  { exact: "passed", history: "failed", viaUnknown: false },
  { exact: "running", history: "failed", viaUnknown: false },
  { exact: "running", history: "passed", viaUnknown: false },
  { exact: "running", history: "passed", viaUnknown: true },
] as const)("shows a $history history result beside $exact details (via unknown: $viaUnknown)", async ({ exact, history, viaUnknown }) => {
  const exitCode = exact === "passed" ? 0 : null;
  const run = makeTestRun({ state: exact, exitCode });
  const detail = makeTestRunDetail();
  detail.stages = [{ ...detail.stages[0], state: exact, exitCode }];
  const error = history === "failed" ? "Compiler failed in history" : null;
  const pages = vi.mocked(api.readTestRuns).mockResolvedValueOnce(page(1, [])).mockResolvedValueOnce(page(1, [run]));
  if (viaUnknown) pages.mockResolvedValueOnce(page(2, [makeTestRun({ state: "unknown" })]));
  pages.mockResolvedValueOnce(page(3, [makeTestRun({ state: history, error })]));
  vi.mocked(api.readTestRun).mockResolvedValueOnce({ run, detail }).mockRejectedValue(new Error("Refresh failed"));
  const rendered = render(view(1));
  await act(async () => fireEvent.change(screen.getByLabelText("View"), { target: { value: "history" } }));
  fireEvent.click(await screen.findByRole("button", { name: /test-one/ }));
  const table = await screen.findByRole("table");
  const details = within(screen.getByLabelText("Run details test-one"));
  if (viaUnknown) {
    await act(async () => rendered.rerender(view(2)));
    expect(details.getByText(/History reports unknown|Execution: unknown/)).toBeVisible();
  }
  await act(async () => rendered.rerender(view(3)));
  expect(details.getByText(new RegExp(`History reports ${history}`))).toBeVisible();
  if (error) expect(details.getByText(error)).toBeVisible();
  expect(details.getByText(/Refresh failed/)).toBeVisible();
  expect(details.getByText(`Execution: ${exact} · Exit: ${exitCode ?? "not recorded"}`)).toBeVisible();
  expect(details.getByRole("table")).toBe(table);
  expect(within(table).getByRole("cell", { name: exact })).toBeVisible();
});

it.each(["none", "passed", "running"])("retains a history failure through unknown and passed until exact detail succeeds (prior detail: %s)", async prior => {
  const priorDetail = prior !== "none";
  const failed = makeTestRun({ state: "failed", exitCode: 1, error: "Compiler failed" });
  const passed = makeTestRun({ state: "passed", exitCode: 0 });
  const exact = { run: passed, detail: makeTestRunDetail() };
  exact.detail.stages = [{ ...exact.detail.stages[0], state: "passed", exitCode: 0 }];
  const pages = vi.mocked(api.readTestRuns).mockResolvedValueOnce(page(1, []));
  const read = vi.mocked(api.readTestRun);
  if (priorDetail) {
    const initial = prior === "running" ? { run: makeTestRun(), detail: makeTestRunDetail() } : exact;
    pages.mockResolvedValueOnce(page(1, [initial.run]));
    read.mockResolvedValueOnce(initial);
  }
  pages.mockResolvedValueOnce(page(2, [failed])).mockResolvedValueOnce(page(3, [makeTestRun({ state: "unknown" })]))
    .mockResolvedValueOnce(page(4, [passed]));
  read.mockRejectedValue(new Error("Details unavailable"));
  const rendered = render(view(1));
  await act(async () => fireEvent.change(screen.getByLabelText("View"), { target: { value: "history" } }));
  fireEvent.click(await screen.findByRole("button", { name: /test-one/ }));
  const details = within(screen.getByLabelText("Run details test-one"));
  const table = priorDetail ? await details.findByRole("table") : null;
  if (priorDetail) await act(async () => rendered.rerender(view(2)));
  expect(await details.findByText(/Details unavailable/)).toBeVisible();
  expect(details.getByText("Compiler failed")).toBeVisible();
  for (const version of [3, 4]) {
    await act(async () => rendered.rerender(view(version)));
    expect(details.getByText("Compiler failed")).toBeVisible();
    expect(details.getByText(/Earlier history reported a failed run/)).toBeVisible();
    if (!table && version === 4) expect(details.getByText("Execution: passed · Exit: 0")).toBeVisible();
    if (prior === "passed" && version === 3) expect(details.getByText(/History reports unknown/)).toBeVisible();
    if (prior === "running" && version === 3) {
      expect(details.getByText(/Execution: unknown/)).toBeVisible();
      expect(within(table!).getByRole("cell", { name: "interrupted" })).toBeVisible();
    }
    if (table) {
      expect(details.getByRole("table")).toBe(table);
      if (prior === "passed") expect(details.getByText("Execution: passed · Exit: 0")).toBeVisible();
    }
  }
  read.mockResolvedValueOnce(exact);
  await act(async () => fireEvent.click(details.getByRole("button", { name: "Refresh details" })));
  expect(details.queryByText(/Compiler failed|history.*failed/i)).toBeNull();
});

it("keeps a newly reported restart risk after filtering out the run until exact detail clears it", async () => {
  const run = makeTestRun({ restartWouldVoidEvidence: false });
  const exact = { run, detail: makeTestRunDetail() };
  let showPage!: (result: api.TestRunPage) => void;
  let fail!: (error: Error) => void;
  vi.mocked(api.readTestRuns).mockResolvedValueOnce(page(1, [run]))
    .mockImplementationOnce(() => new Promise(done => { showPage = done; }))
    .mockResolvedValueOnce(page(2, []));
  vi.mocked(api.readTestRun).mockResolvedValueOnce(exact)
    .mockImplementationOnce(() => new Promise((_, reject) => { fail = reject; }))
    .mockResolvedValueOnce(exact);
  const rendered = render(view(1));
  fireEvent.click(await screen.findByRole("button", { name: /test-one/ }));
  const details = within(screen.getByLabelText("Run details test-one"));
  const table = await details.findByRole("table");
  await act(async () => rendered.rerender(view(2)));
  await act(async () => showPage(page(2, [{ ...run, restartWouldVoidEvidence: true, restartEvidenceReason: "Save at risk" }])));
  const warning = details.getByText(/Save at risk/);
  await act(async () => fail(new Error("Unavailable")));
  expect(warning).toBeVisible();
  await act(async () => fireEvent.change(screen.getByLabelText("State"), { target: { value: "failed" } }));
  expect(screen.getByText("No test runs match these filters.")).toBeVisible();
  expect(warning).toBeVisible();
  expect(details.queryByText(/no pending evidence/)).toBeNull();
  expect(details.getByRole("table")).toBe(table);
  await act(async () => fireEvent.click(details.getByRole("button", { name: "Refresh details" })));
  expect(details.queryByText(/Save at risk/)).toBeNull();
  expect(details.getByText(/no pending evidence/)).toBeInTheDocument();
});

it("keeps a confirmed writer exit when a late history page still reports running", async () => {
  const run = makeTestRun({ state: "unknown", unknownReason: "resultsUnreadable", currentStage: null,
    restartWouldVoidEvidence: false });
  const limitations = "The worker has ended. The results are unreadable.";
  let showPage!: (result: api.TestRunPage) => void;
  vi.mocked(api.readTestRuns).mockImplementationOnce(() => new Promise(done => { showPage = done; }));
  vi.mocked(api.readTestRun)
    .mockResolvedValueOnce({ run, detail: makeTestRunDetail({ resultsUnreadableAfterExit: true, limitations, stages: [] }) })
    .mockRejectedValueOnce(new Error("Read failed"))
    .mockResolvedValueOnce({ run: makeTestRun({ state: "passed", exitCode: 0 }), detail: makeTestRunDetail() });
  render(view(1, { runId: run.runId, runDir: run.runDir }));
  expect(await screen.findByRole("alert")).toHaveTextContent(limitations);
  const details = within(screen.getByLabelText("Run details test-one"));
  await act(async () => showPage(page(2, [makeTestRun({ state: "running", restartWouldVoidEvidence: true,
    restartEvidenceReason: "Pending verification" })])));
  expect(details.getByText("Execution: unknown · Exit: not recorded")).toBeVisible();
  expect(details.getByText(/Pending verification/)).toBeVisible();
  expect(details.getByRole("alert")).toHaveTextContent(limitations);
  const refresh = details.getByRole("button", { name: "Refresh details" });
  await act(async () => fireEvent.click(refresh));
  expect(details.getByText(/Read failed/)).toBeVisible();
  expect(details.getByText(/Execution: unknown/)).toBeVisible();
  expect(details.queryByRole("table")).toBeNull();
  await act(async () => fireEvent.click(refresh));
  expect(details.getByText(/Execution: passed/)).toBeVisible();
  expect(details.queryByRole("alert")).toBeNull();
});

it.each([
  { state: "passed", exitCode: 0, history: "running" },
  { state: "failed", exitCode: 1, history: "running" },
  { state: "passed", exitCode: 0, history: "unknown" },
  { state: "passed", exitCode: 0, history: "failed" },
] as const)("keeps the exact $state outcome with its stages when late history reports $history", async ({ state, exitCode, history }) => {
  const run = makeTestRun({ state, exitCode, currentStage: null, restartWouldVoidEvidence: false });
  const detail = makeTestRunDetail();
  detail.stages = [{ ...detail.stages[0], state, exitCode }];
  let showPage!: (result: api.TestRunPage) => void;
  vi.mocked(api.readTestRuns).mockImplementationOnce(() => new Promise(done => { showPage = done; }));
  vi.mocked(api.readTestRun).mockResolvedValue({ run, detail });
  render(view(1, { runId: run.runId, runDir: run.runDir }));
  const table = await screen.findByRole("table");
  const details = within(screen.getByLabelText("Run details test-one"));
  const row = makeTestRun({ state: history, restartWouldVoidEvidence: true, restartEvidenceReason: "Pending verification" });
  await act(async () => showPage(page(2, [row])));
  expect(details.getByText(`Execution: ${state} · Exit: ${exitCode}`)).toBeVisible();
  expect(details.getByRole("table")).toBe(table);
  expect(within(table).getByRole("cell", { name: state })).toBeVisible();
  expect(details.getByText(/Pending verification/)).toBeVisible();
  if (history !== "running") expect(details.getByText(new RegExp(`History reports ${history}`))).toBeVisible();
  await act(async () => fireEvent.click(details.getByRole("button", { name: "Refresh details" })));
  expect(details.queryByText(/History reports|Pending verification/)).toBeNull();
});

it("does not replay a late first page on refreshing details opened from a transcript", async () => {
  const run = makeTestRun({ state: "passed", exitCode: 0, restartWouldVoidEvidence: false });
  const exact = { run, detail: makeTestRunDetail() };
  let showPage!: (result: api.TestRunPage) => void;
  let finish!: (result: typeof exact) => void;
  vi.mocked(api.readTestRuns).mockImplementationOnce(() => new Promise(done => { showPage = done; }));
  vi.mocked(api.readTestRun).mockResolvedValueOnce(exact)
    .mockImplementationOnce(() => new Promise(done => { finish = done; }));
  render(view(1, { runId: run.runId, runDir: run.runDir }));
  const table = await screen.findByRole("table");
  const details = within(screen.getByLabelText("Run details test-one"));
  const old = makeTestRun({ state: "running", restartWouldVoidEvidence: true, restartEvidenceReason: "Older warning" });
  await act(async () => showPage(page(1, [old])));
  expect(screen.getByRole("button", { name: /test-one/ })).toHaveTextContent("running");
  fireEvent.click(details.getByRole("button", { name: "Refresh details" }));
  expect(details.getByRole("status")).toHaveTextContent("Refreshing details");
  expect(details.queryByText(/Older warning/)).toBeNull();
  expect(details.getByText(/passed · Exit: 0/)).toBeVisible();
  expect(details.getByRole("table")).toBe(table);
  await act(async () => finish(exact));
});

it.each(["before", "after"])("keeps a newer page warning received %s the exact reply but ahead of the stream", async order => {
  const run = makeTestRun({ state: "passed", restartWouldVoidEvidence: false });
  const risk = { ...run, restartWouldVoidEvidence: true, restartEvidenceReason: "Unsaved result" };
  const exact = { run, detail: makeTestRunDetail() };
  let finish!: (result: typeof exact) => void;
  let showPage!: (result: api.TestRunPage) => void;
  vi.mocked(api.readTestRuns).mockImplementationOnce(() => new Promise(done => { showPage = done; }))
    .mockResolvedValueOnce(page(2, [{ ...risk }]));
  vi.mocked(api.readTestRun).mockImplementationOnce(() => new Promise(done => { finish = done; }))
    .mockRejectedValueOnce(new Error("Refresh failed")).mockResolvedValueOnce(exact);
  const target = { runId: run.runId, runDir: run.runDir };
  const rendered = render(view(1, target));
  if (order === "after") await act(async () => finish(exact));
  await act(async () => showPage(page(2, [risk])));
  if (order === "before") await act(async () => finish(exact));
  const details = within(screen.getByLabelText("Run details test-one"));
  const table = details.getByRole("table");
  expect(details.getByText(/Unsaved result/)).toBeVisible();
  await act(async () => rendered.rerender(view(2, target)));
  expect(details.getByRole("alert")).toHaveTextContent("Refresh failed");
  expect(details.getByText(/Unsaved result/)).toBeVisible();
  expect(details.queryByText(/no pending evidence/)).toBeNull();
  expect(details.getByRole("table")).toBe(table);
  await act(async () => fireEvent.click(details.getByRole("button", { name: "Refresh details" })));
  expect(details.queryByText(/Unsaved result/)).toBeNull();
  expect(details.getByText(/no pending evidence/)).toBeInTheDocument();
});

it("keeps the selected warning and paths after a failed first read and a filter change", async () => {
  const run = makeTestRun({ state: "running", restartWouldVoidEvidence: true, restartEvidenceReason: "Unsaved result",
    runDir: "C:/runs/one", worktree: "C:/repo/one" });
  vi.mocked(api.readTestRuns).mockResolvedValueOnce(page(1, [run])).mockResolvedValueOnce(page(1, []));
  vi.mocked(api.readTestRun).mockRejectedValueOnce(new Error("Unavailable"))
    .mockResolvedValueOnce({ run: { ...run, restartWouldVoidEvidence: false, restartEvidenceReason: undefined }, detail: makeTestRunDetail() });
  render(view(1));
  fireEvent.click(await screen.findByRole("button", { name: /test-one/ }));
  const details = within(screen.getByLabelText("Run details test-one"));
  expect(await details.findByRole("alert")).toHaveTextContent("Unavailable");
  await act(async () => fireEvent.change(screen.getByLabelText("State"), { target: { value: "failed" } }));
  expect(screen.getByText("No test runs match these filters.")).toBeVisible();
  expect(details.getByText(/Unsaved result/)).toBeVisible();
  expect(details.getByText(run.runDir)).toBeVisible();
  expect(details.getByText("C:/repo/one")).toBeVisible();
  expect(details.getByRole("alert")).toHaveTextContent("Unavailable");
  expect(api.readTestRun).toHaveBeenCalledTimes(1);
  await act(async () => fireEvent.click(details.getByRole("button", { name: "Refresh details" })));
  expect(details.queryByText(/Unsaved result/)).toBeNull();
  expect(details.getByRole("table")).toBeVisible();
});

it("keeps the selected warning and paths when another view returns an older row", async () => {
  const newer = makeTestRun({ restartWouldVoidEvidence: true, restartEvidenceReason: "Unsaved result",
    runDir: "C:/runs/current", worktree: "C:/repo/current" });
  const older = makeTestRun({ restartWouldVoidEvidence: false, runDir: "C:/runs/old", worktree: "C:/repo/old" });
  // Both pages satisfy the stream revision. The first already saw a newer update.
  vi.mocked(api.readTestRuns).mockResolvedValueOnce(page(3, [newer])).mockResolvedValueOnce(page(2, [older]));
  vi.mocked(api.readTestRun).mockRejectedValueOnce(new Error("Unavailable"));
  render(view(2));
  fireEvent.click(await screen.findByRole("button", { name: /test-one/ }));
  const details = within(screen.getByLabelText("Run details test-one"));
  expect(await details.findByRole("alert")).toHaveTextContent("Unavailable");
  await act(async () => fireEvent.change(screen.getByLabelText("View"), { target: { value: "history" } }));
  expect(screen.getByRole("button", { name: /test-one/ })).not.toHaveTextContent("would void evidence");
  expect(details.getByText(/Unsaved result/)).toBeVisible();
  expect(details.getByText(newer.runDir)).toBeVisible();
  expect(details.getByText("C:/repo/current")).toBeVisible();
  expect(details.queryByText(older.runDir)).toBeNull();
});

it("explains unknown restart impact and pending tracking on a passed attention row", async () => {
  const run = makeTestRun({ state: "passed", exitCode: 0, restartWouldVoidEvidence: null, trackingDurability: "pending" });
  vi.mocked(api.readTestRuns).mockResolvedValueOnce(page(1, [])).mockResolvedValueOnce(page(1, [run]));
  vi.mocked(api.readTestRun).mockResolvedValueOnce({ run, detail: makeTestRunDetail() });
  render(view(1));
  await screen.findByText("No test runs match these filters.");
  fireEvent.change(screen.getByLabelText("View"), { target: { value: "attention" } });
  const row = await screen.findByRole("button", { name: /test-one/ });
  await act(async () => fireEvent.click(row));
  for (const section of [row, screen.getByLabelText("Run details test-one")]) {
    expect(within(section).getByText(/Execution: passed/)).toBeVisible();
    expect(within(section).getByText(/Restart impact unknown/)).toBeVisible();
    expect(within(section).getByText(/Save pending/)).toBeVisible();
    expect(section).not.toHaveTextContent("would void evidence");
  }
});

it("refreshes selected detail on invalidation, rejects its older reply, and keeps the exact selection after leaving the active list", async () => {
  const read = vi.mocked(api.readTestRuns).mockResolvedValueOnce(page(1));
  let oldReply!: (result: Awaited<ReturnType<typeof api.readTestRun>>) => void;
  const exact = vi.mocked(api.readTestRun).mockImplementationOnce(() => new Promise(done => { oldReply = done; }));
  const rendered = render(view(1));
  const list = screen.getByLabelText("Discovered runs");
  fireEvent.click(await within(list).findByRole("button", { name: /test-one/ }));
  await waitFor(() => expect(exact).toHaveBeenCalledTimes(1));
  const oldSignal = exact.mock.calls[0][1];
  read.mockResolvedValueOnce(page(2, []));
  exact.mockResolvedValueOnce({ run: makeTestRun({ state: "passed" }),
    detail: makeTestRunDetail({ limitations: "Current retained proof" }) });
  rendered.rerender(view(2));
  expect(await screen.findByText("Current retained proof")).toBeInTheDocument();
  expect(oldSignal?.aborted).toBe(true);
  expect(exact).toHaveBeenCalledTimes(2);
  await act(async () => oldReply({ run: makeTestRun(), detail: makeTestRunDetail({ limitations: "Stale proof" }) }));
  expect(screen.queryByText("Stale proof")).not.toBeInTheDocument();
  expect(screen.getByLabelText("Run details test-one")).toHaveTextContent("Execution: passed");
  expect(read).toHaveBeenCalledTimes(2);
});

it("keeps View, Project and State filters without a Session control or history scan", async () => {
  const read = vi.mocked(api.readTestRuns).mockResolvedValue(page(1));
  render(view(1));
  await screen.findByRole("button", { name: /test-one/ });
  expect(screen.getAllByRole("combobox")).toHaveLength(3);
  expect(screen.queryByRole("combobox", { name: "Session" })).not.toBeInTheDocument();
  fireEvent.change(screen.getByLabelText("View"), { target: { value: "attention" } });
  await waitFor(() => expect(read).toHaveBeenCalledTimes(2));
  fireEvent.change(screen.getByLabelText("State"), { target: { value: "unknown" } });
  await waitFor(() => expect(read).toHaveBeenCalledTimes(3));
  expect(read.mock.calls[2][2]).toBeUndefined();
  expect(read.mock.calls[2][3]).toEqual({ sessionId: "", state: "unknown", view: "attention" });
  fireEvent.change(screen.getByLabelText("Project"), { target: { value: "project-a" } });
  await waitFor(() => expect(read).toHaveBeenCalledTimes(4));
  expect(read.mock.calls[3][0]).toBe("project-a");
  expect(read.mock.calls[3][2]).toBeUndefined();
  expect(read.mock.calls[3][3]).toEqual({ sessionId: "", state: "unknown", view: "attention" });
});

it("names the session-link scope, sends it to the paged query and clears it without clearing State", async () => {
  const read = vi.mocked(api.readTestRuns)
    .mockResolvedValueOnce(page(1))
    .mockResolvedValueOnce(page(1))
    .mockResolvedValueOnce(page(1, []))
    .mockResolvedValueOnce(page(1, [makeTestRun({ runId: "other-failed", ownerSessionId: "other", notifySessionId: null, state: "failed" })]));
  render(view(1, undefined, "session-owner"));
  await screen.findByText("test-one");
  expect(screen.getByText(/Showing runs for/)).toHaveTextContent("Owner");
  expect(read.mock.calls[0][3]).toEqual({ sessionId: "session-owner", state: "", view: "active" });
  expect(screen.queryByRole("combobox", { name: "Session" })).not.toBeInTheDocument();
  fireEvent.change(screen.getByLabelText("View"), { target: { value: "history" } });
  await screen.findByText("test-one");
  expect(read.mock.calls[1][3]).toEqual({ sessionId: "session-owner", state: "", view: "history" });
  fireEvent.change(screen.getByLabelText("State"), { target: { value: "failed" } });
  await screen.findByText("No test runs match these filters.");
  expect(read.mock.calls[2][3]).toEqual({ sessionId: "session-owner", state: "failed", view: "history" });
  fireEvent.click(screen.getByRole("button", { name: "Show all runs" }));
  await screen.findByText("other-failed");
  expect(read).toHaveBeenCalledTimes(4);
  expect(read.mock.calls[3][3]).toEqual({ sessionId: "", state: "failed", view: "history" });
  expect(screen.getByLabelText("State")).toHaveValue("failed");
  expect(screen.queryByText(/Showing runs for/)).not.toBeInTheDocument();
});

it("preserves the recorded literal path when exact detail is unavailable without treating omitted rows as missing", async () => {
  vi.mocked(api.readTestRuns).mockResolvedValue(page(1, []));
  vi.mocked(api.readTestRun).mockRejectedValue(new Error("Retained detail unavailable"));
  const path = "C:/repo/$cash/$(command)/archived records/review-runs/retained";
  render(view(1, { runId: "retained", runDir: path }));
  expect(await screen.findByRole("alert")).toHaveTextContent("Retained detail unavailable");
  expect(screen.getByText(path)).toBeVisible();
  expect(screen.getByText("node scripts/test-launcher.mjs summary RUN_DIRECTORY")).toBeInTheDocument();
  expect(screen.queryByText(/not currently indexed/)).not.toBeInTheDocument();
  expect(api.readTestRun).toHaveBeenCalledTimes(1);
});
