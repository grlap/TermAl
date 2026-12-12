// List/detail/read races for the read-only Test Runs surface. Uses wire fixtures,
// not a launcher process; HTTP encoding is tested separately at the API seam.
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";
import * as api from "../test-runs-api";
import { TestRunsContext } from "../test-runs-context";
import { makeTestRun, makeTestRunDetail } from "../test-runs-fixtures";
import type { TestRunSummary } from "../test-runs";
import { TestRunsPanel } from "./TestRunsPanel";

vi.mock("../test-runs-api", () => ({ readTestRuns: vi.fn(), readTestRun: vi.fn(), readTestRunLog: vi.fn() }));
afterEach(() => { cleanup(); vi.restoreAllMocks(); });
beforeEach(() => {
  vi.mocked(api.readTestRuns).mockReset();
  vi.mocked(api.readTestRuns).mockResolvedValue({ runs: [], limit: 100, nextCursor: null });
  vi.mocked(api.readTestRun).mockReset();
  vi.mocked(api.readTestRunLog).mockReset();
  vi.mocked(api.readTestRun).mockImplementation(async runId => ({ run: makeTestRun({ runId }), detail: makeTestRunDetail() }));
  vi.mocked(api.readTestRunLog).mockResolvedValue({ text: "tail output", truncated: true, size: 90000 });
});
function view(runs: TestRunSummary[], initialSessionId: string | null = null) {
  return <TestRunsContext.Provider value={{ runs, open: vi.fn(), snapshotReady: true }}>
    <TestRunsPanel projects={[]} sessions={[]} initialSessionId={initialSessionId} />
  </TestRunsContext.Provider>;
}
function selectRun(id = "test-one") {
  fireEvent.click(within(screen.getByLabelText("Discovered runs")).getByRole("button", { name: new RegExp(id) }));
}

function mockBrowserClipboard(allowFallback = true) {
  const originalClipboard = Object.getOwnPropertyDescriptor(navigator, "clipboard");
  const originalCommand = Object.getOwnPropertyDescriptor(document, "execCommand");
  let contents = "";
  const writeText = vi.fn(async (text: string) => { contents = text; });
  const fallback = vi.fn(() => {
    if (allowFallback) contents = (document.activeElement as HTMLTextAreaElement).value;
    return allowFallback;
  });
  onTestFinished(() => {
    if (originalClipboard) Object.defineProperty(navigator, "clipboard", originalClipboard);
    else Reflect.deleteProperty(navigator, "clipboard");
    if (originalCommand) Object.defineProperty(document, "execCommand", originalCommand);
    else Reflect.deleteProperty(document, "execCommand");
  });
  Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
  Object.defineProperty(document, "execCommand", { configurable: true, value: fallback });
  return { writeText, fallback, read: () => contents };
}

describe("Test Runs panel", () => {
  it("shows the confirmed unreadable result instead of a stale passing summary", async () => {
    const previous = makeTestRun({ state: "passed", exitCode: 0 });
    const run = makeTestRun({ state: "unknown", exitCode: null, stages: [] });
    const limitations = "The worker has ended. Preserve the unreadable results.json.";
    vi.mocked(api.readTestRun).mockResolvedValueOnce({
      run, detail: makeTestRunDetail({ resultsUnreadableAfterExit: true, limitations, stages: [] }),
    });
    render(view([previous]));
    await act(async () => { selectRun(); });
    const details = within(screen.getByLabelText("Run details test-one"));
    expect(details.getByRole("alert")).toHaveTextContent(limitations);
    expect(details.getByText("Execution: unknown · Exit: not recorded")).toBeInTheDocument();
    expect(details.queryByText(/Execution: passed/)).not.toBeInTheDocument();
    expect(details.queryByRole("table")).not.toBeInTheDocument();
  });

  it("shows the fresh unknown verdict for an incomplete replacement", async () => {
    const previous = makeTestRun({ state: "passed", exitCode: 0 });
    const run = makeTestRun({ state: "unknown", exitCode: null });
    vi.mocked(api.readTestRun).mockResolvedValueOnce({ run, detail: makeTestRunDetail() });
    render(view([previous]));
    await act(async () => { selectRun(); });
    const details = within(screen.getByLabelText("Run details test-one"));
    expect(details.getByText("Execution: unknown · Exit: not recorded")).toBeInTheDocument();
    expect(details.getByRole("table")).toBeInTheDocument();
  });

  it.each([
    { trigger: "manual", state: "unknown" },
    { trigger: "live update", state: "unknown" },
    { trigger: "manual", state: "running" },
  ] as const)("keeps a $state verdict during a $trigger refresh", async ({ trigger, state }) => {
    const previous = makeTestRun({ state: "passed", exitCode: 0 });
    const run = makeTestRun({ state, exitCode: null });
    vi.mocked(api.readTestRun).mockResolvedValueOnce({ run, detail: makeTestRunDetail() });
    const rendered = render(view([previous]));
    await act(async () => { selectRun(); });

    let resolve!: (value: Awaited<ReturnType<typeof api.readTestRun>>) => void;
    vi.mocked(api.readTestRun).mockImplementationOnce(() => new Promise(done => { resolve = done; }));
    const details = within(screen.getByLabelText("Run details test-one"));
    if (trigger === "manual") fireEvent.click(details.getByRole("button", { name: "Refresh details" }));
    else rendered.rerender(view([{ ...previous }]));
    expect(details.getByRole("status")).toHaveTextContent("Refreshing details");
    expect(details.getByText(`Execution: ${state} · Exit: not recorded`)).toBeInTheDocument();
    expect(details.queryByText(/Execution: passed/)).not.toBeInTheDocument();
    expect(details.getByRole("table")).toBeInTheDocument();

    await act(async () => resolve({ run: previous, detail: makeTestRunDetail() }));
    expect(details.getByText("Execution: passed · Exit: 0")).toBeInTheDocument();
  });

  it("shows actual source observations separately from legacy fingerprint history and credit", async () => {
    const run = makeTestRun({ state: "failed", exitCode: 1 });
    const source = { commit: "a".repeat(40), tree: "b".repeat(40), submodules: [], changes: [] };
    const after = { ...source, changes: [{ path: "new.txt", status: "??", origin: null,
      blob: "c".repeat(40), mode: "100644" }] };
    vi.mocked(api.readTestRun).mockResolvedValue({ run, detail: makeTestRunDetail({
      sourceId: source, sourceIdBefore: source, sourceIdAfter: after, sourceComparison: "mismatched",
      expectedFingerprint: "legacy-value-that-cannot-prove-source", before: "old", after: "old",
    }) });
    render(view([run]));
    selectRun();
    const summary = await screen.findByText("Source input: mismatched");
    const sourceDetails = summary.closest("details")!;
    sourceDetails.open = true;
    expect(sourceDetails).toHaveTextContent("new.txt");
    expect(sourceDetails).toHaveTextContent(source.commit);
    expect(sourceDetails).toHaveTextContent("does not establish host check credit");
    expect(screen.queryByText("Historical fingerprint")).not.toBeInTheDocument();
    expect(screen.queryByText("legacy-value-that-cannot-prove-source")).not.toBeInTheDocument();
  });

  it("shows a failed observation save on a card whose registration is durable", async () => {
    const run = makeTestRun({ registrationState: "registered", trackingDurability: "durable",
      supersededRunIds: ["observed-a", "observed-b"], failedObservationIds: ["observed-a", "observed-b"] });
    const healthy = makeTestRun({ runId: "test-healthy", registrationState: "registered",
      trackingDurability: "durable", supersededRunIds: ["observed-c"] });
    vi.mocked(api.readTestRun).mockImplementation(async id => ({
      run: id === healthy.runId ? healthy : run, detail: makeTestRunDetail(),
    }));
    render(view([run, healthy]));
    const rows = screen.getByLabelText("Discovered runs");
    expect(within(rows).getByText("Tracking: registered · durable · observation save failed (2)")).toBeInTheDocument();
    expect(within(rows).getByRole("button", { name: /test-healthy/ })).not.toHaveTextContent("observation save failed");
    await act(async () => { selectRun(); });
    const details = await screen.findByLabelText("Run details test-one");
    expect(details).toHaveTextContent("Tracking: registered · durable · observation save failed (2)");
    await act(async () => { selectRun(healthy.runId); });
    const healthyDetails = screen.getByLabelText("Run details test-healthy");
    fireEvent.click(within(healthyDetails).getByText("Tracking and verification"));
    expect(within(healthyDetails).getByText("Tracking: registered · durable")).toBeVisible();
  });
  it("keeps session-link scope and state filtering without a session picker or execution controls", () => {
    render(view([
      makeTestRun(),
      makeTestRun({ runId: "test-owned", ownerSessionId: "session-coordinator", notifySessionId: null }),
      makeTestRun({ runId: "test-other", state: "passed", ownerSessionId: "other", notifySessionId: null }),
    ], "session-coordinator"));
    expect(screen.getByText("test-one")).toBeInTheDocument();
    expect(screen.getByText("test-owned")).toBeInTheDocument();
    expect(screen.queryByText("test-other")).not.toBeInTheDocument();
    expect(screen.queryByRole("combobox", { name: "Session" })).not.toBeInTheDocument();
    fireEvent.change(screen.getByLabelText("State"), { target: { value: "unknown" } });
    expect(screen.getByText("No test runs match these filters.")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /cancel|rerun|start run/i })).not.toBeInTheDocument();
  });
  it("shows runs from every session when opened without a session link", () => {
    render(view([makeTestRun(), makeTestRun({ runId: "test-other", ownerSessionId: "delegated-child", notifySessionId: null })]));
    expect(screen.getByText("test-one")).toBeInTheDocument();
    expect(screen.getByText("test-other")).toBeInTheDocument();
    expect(screen.getByText("Owner: delegated-child")).toBeInTheDocument();
    expect(screen.getByText("Notify: session-coordinator")).toBeInTheDocument();
    expect(screen.queryByRole("combobox", { name: "Session" })).not.toBeInTheDocument();
    expect(screen.queryByRole("option", { name: "All sessions" })).not.toBeInTheDocument();
  });
  it("names a session-link scope and clears it without clearing the State filter", () => {
    render(view([makeTestRun(), makeTestRun({ runId: "test-other-failed", state: "failed", ownerSessionId: "other", notifySessionId: null })], "session-coordinator"));
    expect(screen.getByText(/Showing runs for/)).toHaveTextContent("session-coordinator");
    fireEvent.change(screen.getByLabelText("State"), { target: { value: "failed" } });
    expect(screen.getByText("No test runs match these filters.")).toBeInTheDocument();
    expect(screen.queryByText("test-other-failed")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Show all runs" }));
    expect(screen.getByText("test-other-failed")).toBeInTheDocument();
    expect(screen.getByLabelText("State")).toHaveValue("failed");
    expect(screen.queryByText(/Showing runs for/)).not.toBeInTheDocument();
    expect(screen.queryByRole("combobox", { name: "Session" })).not.toBeInTheDocument();
  });
  it("shows unknown/interrupted and unrun, diagnostics and truncated log tails", async () => {
    const run = makeTestRun({ state: "unknown" });
    const base = makeTestRunDetail().stages[0];
    vi.mocked(api.readTestRun).mockResolvedValue({ run, detail: makeTestRunDetail({ stages: [
      base,
      { ...base, name: "ui-tests", state: "unrun", log: null, startedAt: null },
      { ...base, name: "failed-check", state: "failed", exitCode: 1, diagnostics: { text: "original failure", truncated: true } },
    ] }) });
    render(view([run]));
    selectRun();
    expect(await within(await screen.findByLabelText("First failing stage")).findByText("original failure")).toBeInTheDocument();
    const rows = screen.getAllByRole("row");
    expect(rows[1]).toHaveTextContent("interrupted");
    expect(rows[2]).toHaveTextContent("unrun");
    expect(screen.getByRole("button", { name: "View ui-tests log" })).toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: "View rust-tests log" }));
    expect(await screen.findByText("tail output")).toBeInTheDocument();
    expect(screen.getByText("90000 bytes total · truncated tail")).toBeInTheDocument();
    expect(screen.getByText(/Unknown does not mean passed/)).toBeInTheDocument();
  });
  it("refetches equal-summary detail changes but refreshes a log only on request", async () => {
    const run = makeTestRun();
    const rendered = render(view([run]));
    await act(async () => { selectRun(); });
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "View rust-tests log" })));
    expect(screen.getByText("tail output")).toBeInTheDocument();
    await act(async () => rendered.rerender(view([{ ...run }])));
    expect(api.readTestRun).toHaveBeenCalledTimes(2);
    expect(screen.getByRole("button", { name: "View rust-tests log" })).toBeInTheDocument();
    expect(api.readTestRunLog).toHaveBeenCalledTimes(1);
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Refresh log tail" })));
    expect(api.readTestRunLog).toHaveBeenCalledTimes(2);
  });
  it.each(["success", "failure"] as const)("keeps same-run reading state mounted through refresh %s", async outcome => {
    const run = makeTestRun();
    const rendered = render(view([run]));
    selectRun();
    const logButton = await screen.findByRole("button", { name: "View rust-tests log" });
    fireEvent.click(logButton);
    await screen.findByText("tail output");
    const summary = screen.getByText("Commands and preflight");
    const commands = summary.closest("details")!;
    commands.open = true;
    logButton.focus();
    let resolve!: (value: Awaited<ReturnType<typeof api.readTestRun>>) => void;
    let reject!: (error: Error) => void;
    vi.mocked(api.readTestRun).mockImplementationOnce(() => new Promise((done, fail) => { resolve = done; reject = fail; }));

    rendered.rerender(view([{ ...run }]));
    expect(screen.getByRole("status")).toHaveTextContent("Refreshing details");
    expect(screen.getByText("Commands and preflight")).toBe(summary);
    expect(commands.open).toBe(true);
    expect(logButton).toHaveFocus();
    expect(logButton).toBeInTheDocument();
    expect(screen.getByText("tail output")).toBeInTheDocument();

    await act(async () => {
      if (outcome === "success") resolve({ run, detail: makeTestRunDetail({ limitations: "Updated evidence" }) });
      else reject(new Error("Detail temporarily unavailable"));
    });
    expect(screen.getByText("Commands and preflight")).toBe(summary);
    expect(commands.open).toBe(true);
    expect(logButton).toHaveFocus();
    expect(api.readTestRunLog).toHaveBeenCalledTimes(1);
    if (outcome === "success") expect(screen.getByText("Updated evidence")).toBeInTheDocument();
    else expect(screen.getByRole("alert")).toHaveTextContent("previous detail snapshot; it may be stale");
  });
  it("retains the same log through a failed refresh and replaces its contents on retry", async () => {
    render(view([makeTestRun()]));
    await act(async () => { selectRun(); });
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "View rust-tests log" })));
    const log = screen.getByText("tail output");
    const refresh = screen.getByRole("button", { name: "Refresh log tail" });
    let fail!: (error: Error) => void;
    vi.mocked(api.readTestRunLog).mockImplementationOnce(() => new Promise((_, reject) => { fail = reject; }));
    refresh.focus();
    fireEvent.click(refresh);
    expect(log).toBeInTheDocument();
    expect(refresh).toHaveAttribute("aria-busy", "true");
    expect(refresh).toHaveFocus();
    await act(async () => fail(new Error("Log unavailable")));
    expect(screen.getByRole("alert")).toHaveTextContent(/Log unavailable.*previous/i);
    expect(log).toBeInTheDocument();
    vi.mocked(api.readTestRunLog).mockResolvedValueOnce({ text: "next output", truncated: false, size: 11 });
    await act(async () => fireEvent.click(refresh));
    expect(screen.getByText("next output")).toBe(log);
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it.each(["Run directory", "Worktree"])("ignores a late copy failure after copying %s", async label => {
    const run = makeTestRun({ runDir: "C:/project/.git/worktrees/build/review-runs/test-one" });
    vi.mocked(api.readTestRun).mockResolvedValueOnce({ run, detail: makeTestRunDetail() });
    let rejectFirst!: (error: Error) => void;
    const clipboard = mockBrowserClipboard();
    clipboard.writeText.mockImplementationOnce(() => new Promise<void>((_, reject) => { rejectFirst = reject; }));
    render(view([run]));
    await act(async () => { selectRun(); });
    const details = within(screen.getByLabelText("Run details test-one"));
    fireEvent.click(details.getByRole("button", { name: "Copy run directory" }));
    const copy = details.getByRole("button", { name: `Copy ${label.toLowerCase()}` });
    await act(async () => fireEvent.click(copy));
    expect(copy).toHaveAttribute("title", `${label} copied`);
    await act(async () => rejectFirst(new Error("First copy denied")));
    expect(clipboard.read()).toBe(label === "Worktree" ? run.worktree : run.runDir);
    expect(clipboard.fallback).not.toHaveBeenCalled();
    expect(details.queryByRole("alert")).toBeNull();
    expect(details.getByText(run.runDir)).not.toBeVisible();
    expect(copy).toHaveAttribute("title", `${label} copied`);
  });

  it.each(["same", "split"])("keeps the newer run's path after copying in the %s pane", async pane => {
    const clipboard = mockBrowserClipboard();
    let rejectFirst!: (error: Error) => void;
    clipboard.writeText.mockImplementationOnce(() => new Promise<void>((_, reject) => { rejectFirst = reject; }));
    const next = makeTestRun({ runId: "test-two", worktree: "C:/second" });
    vi.mocked(api.readTestRun).mockResolvedValueOnce({ run: makeTestRun(), detail: makeTestRunDetail() })
      .mockResolvedValueOnce({ run: next, detail: makeTestRunDetail() });
    render(pane === "same" ? view([makeTestRun(), next]) : <>{view([makeTestRun()])}{view([next])}</>);
    await act(async () => fireEvent.click(screen.getByRole("button", { name: /test-one/ })));
    const first = screen.getByRole("button", { name: "Copy run directory" });
    fireEvent.click(first);
    await act(async () => fireEvent.click(screen.getByRole("button", { name: /test-two/ })));
    if (pane === "split") expect(first).toBeVisible();
    const second = within(screen.getByLabelText("Run details test-two"));
    await act(async () => fireEvent.click(second.getByRole("button", { name: "Copy worktree" })));
    await act(async () => rejectFirst(new Error("First copy denied")));
    expect(clipboard.read()).toBe(next.worktree);
    expect(clipboard.fallback).not.toHaveBeenCalled();
    expect(screen.queryByRole("alert")).toBeNull();
    expect(second.getByText("Worktree copied")).toBeInTheDocument();
  });

  it("copies the literal run directory and worktree, with a selectable path after a failed copy", async () => {
    const run = makeTestRun({
      worktree: "C:\\repo with spaces\\.worktrees\\feature-branch-for-build",
      runDir: "C:/repo with spaces/.git/worktrees/build/review-runs/test-$cash & (1)",
    });
    vi.mocked(api.readTestRun).mockResolvedValueOnce({ run, detail: makeTestRunDetail() });
    let finish!: () => void;
    const write = mockBrowserClipboard(false).writeText.mockResolvedValueOnce()
      .mockImplementationOnce(() => new Promise<void>(resolve => { finish = resolve; }))
      .mockRejectedValueOnce(new Error("denied"));
    render(view([run]));
    await act(async () => { selectRun(); });
    const details = within(screen.getByLabelText("Run details test-one"));
    const copy = details.getByRole("button", { name: "Copy run directory" });
    const preview = details.getByLabelText(/Full run directory path .*test-\$cash/);
    expect(details.getByText(run.runDir)).not.toBeVisible();
    fireEvent.click(preview);
    expect(details.getByText(run.runDir)).toBeVisible();
    fireEvent.click(preview);
    copy.focus();
    await act(async () => fireEvent.click(copy));
    expect(write).toHaveBeenCalledWith(run.runDir);
    expect(copy).toHaveFocus();
    expect(details.getByText("Run directory copied")).toHaveAttribute("aria-live", "polite");
    fireEvent.click(copy);
    expect(details.queryByText("Run directory copied")).toBeNull();
    await act(async () => finish());
    expect(details.getByText("Run directory copied")).toBeInTheDocument();
    await act(async () => fireEvent.click(details.getByRole("button", { name: "Copy worktree" })));
    expect(write).toHaveBeenLastCalledWith(run.worktree);
    expect(details.getByRole("alert")).toHaveTextContent(/copy failed/i);
    expect(details.getByText(run.worktree)).toBeVisible();
  });

  it.each([true, false])("preserves focus through the document fallback (copied: %s)", async copied => {
    const clipboard = mockBrowserClipboard(copied);
    clipboard.writeText.mockRejectedValue(new Error("denied"));
    const run = makeTestRun();
    render(view([run]));
    await act(async () => { selectRun(); });
    const copy = screen.getByRole("button", { name: "Copy worktree" });
    copy.focus();
    await act(async () => fireEvent.click(copy));
    expect(clipboard.fallback).toHaveBeenCalledWith("copy");
    expect(copy).toHaveFocus();
    if (copied) {
      expect(clipboard.read()).toBe(run.worktree);
      expect(screen.getByText("Worktree copied")).toBeInTheDocument();
    } else expect(screen.getByRole("alert")).toHaveTextContent("Copy failed");
  });

  it("aborts an old run request and ignores its late result after selection changes", async () => {
    let resolve!: (value: Awaited<ReturnType<typeof api.readTestRun>>) => void;
    let oldSignal: AbortSignal | undefined;
    vi.mocked(api.readTestRun).mockImplementationOnce((_id, signal) => {
      oldSignal = signal;
      return new Promise(done => { resolve = done; });
    });
    render(view([makeTestRun(), makeTestRun({ runId: "test-two" })]));
    selectRun();
    selectRun("test-two");
    await screen.findByRole("button", { name: "View rust-tests log" });
    expect(oldSignal?.aborted).toBe(true);
    await act(async () => resolve({ run: makeTestRun(), detail: makeTestRunDetail({ limitations: "stale result" }) }));
    expect(screen.queryByText("stale result")).not.toBeInTheDocument();
    expect(screen.getByRole("heading", { name: "test-two" })).toBeInTheDocument();
  });
  it("aborts a removed run and presents GET failures instead of retrying automatically", async () => {
    const run = makeTestRun();
    vi.mocked(api.readTestRunLog).mockRejectedValue(new Error("Stage log not found (404)"));
    const rendered = render(view([run]));
    selectRun();
    fireEvent.click(await screen.findByRole("button", { name: "View rust-tests log" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("Stage log not found (404)");
    expect(api.readTestRunLog).toHaveBeenCalledTimes(1);
    rendered.rerender(view([]));
    expect(screen.queryByLabelText("rust-tests log tail")).not.toBeInTheDocument();
  });
});
