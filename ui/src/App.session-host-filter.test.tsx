// Exercises host selection through the real session panel, including its row
// window. Does not inspect implementation or instruction/documentation text.
import { act, cleanup, fireEvent, screen, within } from "@testing-library/react";
import { forwardRef } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import * as api from "./api";
import { makeTestRunActivity, makeTestRunOverview } from "./test-runs-fixtures";
import {
  EventSourceMock, ResizeObserverMock, clickAndSettle,
  createScheduledAnimationFrameMocks, dispatchOpenedStateEvent, flushUiWork, latestEventSource,
  makeSession, makeStateSessionSummary, makeStateResponse, makeWorkspaceLayoutResponse, renderApp, stubScrollIntoView,
  settleAsyncUi,
} from "./app-test-harness";

vi.mock("./MonacoDiffEditor", () => ({
  MonacoDiffEditor: forwardRef(function EditorMock() { return <div />; }),
}));
vi.mock("./MonacoCodeEditor", () => ({
  MonacoCodeEditor: forwardRef(function EditorMock() { return <div />; }),
}));

const originalScrollTo = HTMLElement.prototype.scrollTo;
beforeEach(() => {
  const frames = createScheduledAnimationFrameMocks();
  vi.stubGlobal("requestAnimationFrame", frames.requestAnimationFrameMock);
  vi.stubGlobal("cancelAnimationFrame", frames.cancelAnimationFrameMock);
  vi.stubGlobal("EventSource", EventSourceMock);
  vi.stubGlobal("ResizeObserver", ResizeObserverMock);
  HTMLElement.prototype.scrollTo = vi.fn();
  EventSourceMock.instances = [];
  stubScrollIntoView();
  vi.spyOn(api, "fetchWorkspaceLayout").mockResolvedValue(null);
  vi.spyOn(api, "fetchWorkspaceLayouts").mockResolvedValue({ workspaces: [] });
  vi.spyOn(api, "saveWorkspaceLayout").mockResolvedValue(makeWorkspaceLayoutResponse());
});
afterEach(async () => {
  await act(async () => { cleanup(); await flushUiWork(); });
  vi.useRealTimers();
  HTMLElement.prototype.scrollTo = originalScrollTo;
  window.localStorage.clear();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

const remote = (id: string, enabled = true) => ({
  id, name: id, host: `${id}.local`, transport: "ssh" as const, enabled, port: null, user: null,
});
async function choose(surface: HTMLElement, control: string, option: string) {
  await clickAndSettle(within(surface).getByRole("combobox", { name: control }));
  const choice = within(screen.getByRole("listbox")).getAllByRole("option")
    .find(node => node.querySelector(".combo-option-label")?.textContent?.trim() === option);
  if (!choice) throw new Error(`Missing ${control} choice ${option}`);
  await clickAndSettle(choice);
}
function rowNames(surface: HTMLElement) {
  return Array.from(surface.querySelectorAll(".session-row strong"), node => node.textContent);
}
async function optionLabels(surface: HTMLElement, control: string) {
  await act(async () => {
    fireEvent.click(within(surface).getByRole("combobox", { name: control }));
  });
  const labels = within(screen.getByRole("listbox")).getAllByRole("option")
    .map(node => node.querySelector(".combo-option-label")?.textContent?.trim() ?? "");
  await act(async () => {
    fireEvent.keyDown(window, { key: "Escape" });
  });
  expect(screen.queryByRole("listbox")).not.toBeInTheDocument();
  return labels;
}

describe("session panel host filtering", () => {
  it.each(["docked", "standalone"])("scopes status counts, working breakdown and search to the host in the %s list", async kind => {
    const state = {
      ...makeStateResponse({
        revision: 1, projects: [], orchestrators: [], workspaces: [],
        preferences: { remotes: [remote("Mac")] },
        sessions: [
          makeSession("local-idle", { name: "Local idle" }),
          makeSession("local-active", { name: "Local active", status: "active" }),
          makeSession("remote-active", { name: "Remote active", remoteId: "Mac", status: "active" }),
          { ...makeStateSessionSummary(makeSession("remote-background", { name: "Remote background", remoteId: "Mac" })),
            testRunActivity: makeTestRunActivity({ ownedRunning: 1, backgroundRunning: 1 }) },
          makeSession("remote-asking", { name: "Remote asking", remoteId: "Mac", status: "approval" }),
          makeSession("remote-idle", { name: "Remote idle", remoteId: "Mac" }),
          makeSession("remote-error", { name: "Remote error", remoteId: "Mac", status: "error" }),
        ],
      }),
      testRunOverview: makeTestRunOverview({ total: 1, running: 1 }),
    };
    vi.spyOn(api, "fetchState").mockResolvedValue(state);
    await renderApp();
    await dispatchOpenedStateEvent(latestEventSource(), state);
    await clickAndSettle(await screen.findByRole("button", { name: "Sessions" }));
    const docked = document.querySelector<HTMLElement>(".control-panel-section-sessions")!;
    await choose(docked, "Project", "All projects");
    if (kind === "standalone") {
      await choose(docked, "Host", "Local");
      await clickAndSettle(screen.getByRole("button", { name: "Open tab" }));
    }
    const surfaces = document.querySelectorAll<HTMLElement>(".control-panel-section-sessions");
    const surface = surfaces[surfaces.length - 1];
    await choose(surface, "Project", "All projects");
    await choose(surface, "Host", "Mac");
    const list = within(surface);
    expect(list.getByRole("button", { name: "No filter (5)" })).toBeVisible();
    const working = list.getByRole("button", { name: "Working sessions (2)" });
    expect(working).toHaveAccessibleDescription("1 foreground / 1 background. A session with a foreground turn and background work counts in both.");
    expect(list.getByRole("button", { name: "Asking (1)" })).toBeVisible();
    expect(list.getByRole("button", { name: "Completed (1)" })).toBeVisible();
    expect(list.getByRole("button", { name: "Error (1)" })).toBeVisible();
    await clickAndSettle(working);
    expect(rowNames(surface).sort()).toEqual(["Remote active", "Remote background"]);
    fireEvent.change(list.getByRole("searchbox", { name: "Search sessions" }), { target: { value: "active" } });
    await settleAsyncUi();
    expect(rowNames(surface)).toEqual(["Remote active"]);
    expect(list.getByText("1 matching session")).toBeVisible();
    await choose(surface, "Host", "All hosts");
    expect(rowNames(surface).sort()).toEqual(["Local active", "Remote active"]);
    expect(list.getByText("2 matching sessions")).toBeVisible();
    expect(list.getByRole("button", { name: "No filter (7)" })).toBeVisible();
    expect(list.getByRole("button", { name: "Working sessions (3)" })).toHaveAccessibleDescription("2 foreground / 1 background. A session with a foreground turn and background work counts in both.");
    if (kind === "standalone") {
      expect(within(docked).getByRole("combobox", { name: "Host" })).toHaveTextContent("Local");
      expect(rowNames(docked).sort()).toEqual(["Local active", "Local idle"]);
    }
  });

  it("retains independent host choices after leaving and returning to a standalone Sessions tab", async () => {
    const state = makeStateResponse({
      revision: 1, projects: [], orchestrators: [], workspaces: [],
      preferences: { remotes: [remote("Mac")] },
      sessions: [makeSession("local", { name: "Local" }), makeSession("remote", { name: "Remote", remoteId: "Mac" })],
    });
    vi.spyOn(api, "fetchState").mockResolvedValue(state);
    await renderApp();
    await dispatchOpenedStateEvent(latestEventSource(), state);
    await clickAndSettle(await screen.findByRole("button", { name: "Canvas" }));
    await clickAndSettle(await screen.findByRole("button", { name: "Sessions" }));
    const docked = document.querySelector<HTMLElement>(".control-panel-section-sessions")!;
    await choose(docked, "Host", "Local");
    await clickAndSettle(screen.getByRole("button", { name: "Open tab" }));
    const sessionsTab = screen.getByRole("tab", { name: /^Sessions/ });
    const pane = sessionsTab.closest<HTMLElement>(".workspace-pane")!;
    const standalone = pane.querySelector<HTMLElement>(".control-panel-section-sessions")!;
    await choose(standalone, "Host", "Mac");
    expect(rowNames(standalone)).toEqual(["Remote"]);
    await clickAndSettle(within(pane).getByRole("tab", { name: /Canvas/ }));
    expect(standalone).not.toBeInTheDocument();
    await clickAndSettle(sessionsTab);
    const restored = pane.querySelector<HTMLElement>(".control-panel-section-sessions")!;
    expect(within(restored).getByRole("combobox", { name: "Host" })).toHaveTextContent("Mac");
    expect(rowNames(restored)).toEqual(["Remote"]);
    expect(within(docked).getByRole("combobox", { name: "Host" })).toHaveTextContent("Local");
    expect(rowNames(docked)).toEqual(["Local"]);
  });

  it.each(["docked", "standalone"])("keeps delegation children out while combining host, project and search in the %s list", async kind => {
    const state = makeStateResponse({
      revision: 1, orchestrators: [], workspaces: [],
      projects: [
        { id: "p1", name: "One", rootPath: "/one" },
        { id: "p2", name: "Two", rootPath: "/two", remoteId: "Mac" },
      ],
      preferences: { remotes: [remote("Mac"), remote("Offline", false)] },
      sessions: [
        makeSession("local", { name: "Local work", projectId: "p1" }),
        makeSession("remote", { name: "Remote work", projectId: "p1", remoteId: "Mac" }),
        makeSession("local-child", { name: "Local child", projectId: "p1", parentDelegationId: "delegation-1" }),
        makeSession("remote-child", { name: "Remote child", projectId: "p1", remoteId: "Mac", mirroredDelegationChild: true }),
        makeSession("other", { name: "Remote other", projectId: "p2" }),
      ],
    });
    vi.spyOn(api, "fetchState").mockResolvedValue(state);
    await renderApp();
    await dispatchOpenedStateEvent(latestEventSource(), state);
    await clickAndSettle(await screen.findByRole("button", { name: "Sessions" }));
    if (kind === "standalone") await clickAndSettle(screen.getByRole("button", { name: "Open tab" }));
    const surfaces = document.querySelectorAll<HTMLElement>(".control-panel-section-sessions");
    const surface = surfaces[surfaces.length - 1];
    if (kind === "standalone") {
      expect(within(surface).getByRole("combobox", { name: "Project" })).toHaveTextContent("One");
      expect(rowNames(surface).sort()).toEqual(["Local work", "Remote work"]);
    }
    await choose(surface, "Project", "All projects");
    expect(within(surface).getByRole("combobox", { name: "Host" })).toHaveTextContent("All hosts");
    expect(rowNames(surface).sort()).toEqual(["Local work", "Remote other", "Remote work"]);
    await choose(surface, "Host", "Local");
    expect(rowNames(surface)).toEqual(["Local work"]);
    await choose(surface, "Host", "Mac");
    expect(rowNames(surface).sort()).toEqual(["Remote other", "Remote work"]);
    await choose(surface, "Project", "One");
    expect(rowNames(surface)).toEqual(["Remote work"]);
    fireEvent.change(within(surface).getByRole("searchbox", { name: "Search sessions" }), { target: { value: "Local work" } });
    await settleAsyncUi();
    expect(rowNames(surface)).toEqual([]);
    await choose(surface, "Host", "All hosts");
    expect(rowNames(surface)).toEqual(["Local work"]);
    await choose(surface, "Host", "Offline");
    expect(rowNames(surface)).toEqual([]);
    await choose(surface, "Host", "All hosts");
    expect(rowNames(surface)).toEqual(["Local work"]);
  });

  it("keeps the docked Files and Git context when an owner classifies a cached mirror", async () => {
    const workdir = "/remote/review";
    const child = makeSession("remote-child", {
      name: "Remote reviewer", remoteId: "Mac", workdir, sessionMutationStamp: 7,
    });
    const legacy = makeStateResponse({
      revision: 1,
      projects: [],
      orchestrators: [],
      workspaces: [],
      preferences: { remotes: [remote("Mac")] },
      sessions: [child],
    });
    vi.spyOn(api, "fetchState").mockResolvedValue(legacy);
    vi.mocked(api.fetchWorkspaceLayout).mockResolvedValue(makeWorkspaceLayoutResponse({
      workspace: {
        root: { type: "pane", paneId: "pane-control" },
        panes: [{
          id: "pane-control",
          tabs: [{ id: "tab-control", kind: "controlPanel", originSessionId: null }],
          activeTabId: "tab-control",
          activeSessionId: null,
          viewMode: "controlPanel",
          lastSessionViewMode: "session",
          sourcePath: null,
        }],
        activePaneId: "pane-control",
        lastContentPaneId: null,
        lastViewerPaneId: null,
      },
    }));
    const readDirectory = vi.spyOn(api, "fetchDirectory").mockResolvedValue({
      path: workdir, name: "review", entries: [],
    });
    const readGitStatus = vi.spyOn(api, "fetchGitStatus").mockResolvedValue({
      workdir, repoRoot: workdir, files: [], ahead: 0, behind: 0, isClean: true,
    });
    await renderApp();
    await dispatchOpenedStateEvent(latestEventSource(), legacy);
    await clickAndSettle(await screen.findByRole("button", { name: "Sessions" }));
    const sessionsPanel = document.querySelector<HTMLElement>(".control-panel-section-sessions")!;
    expect(rowNames(sessionsPanel)).toEqual(["Remote reviewer"]);

    await dispatchOpenedStateEvent(latestEventSource(), {
      ...legacy,
      revision: 2,
      mirroredDelegationChildIds: [child.id],
    });
    expect(rowNames(sessionsPanel)).toEqual([]);

    readDirectory.mockClear();
    readGitStatus.mockClear();
    await clickAndSettle(screen.getByRole("button", { name: "Files" }));
    expect(screen.getByRole("button", { name: "Open tab" })).toBeEnabled();
    expect(readDirectory).toHaveBeenCalledWith(workdir, expect.objectContaining({ sessionId: child.id }));
    await clickAndSettle(screen.getByRole("button", { name: "Git status" }));
    expect(screen.getByRole("button", { name: "Open tab" })).toBeEnabled();
    expect(readGitStatus).toHaveBeenCalledWith(workdir, child.id, expect.anything());
  });

  it("keeps many sessions windowed and finds a remote row outside the initial window", async () => {
    const state = makeStateResponse({
      revision: 1, projects: [], orchestrators: [], workspaces: [],
      preferences: { remotes: [remote("Mac")] },
      sessions: Array.from({ length: 1000 }, (_, i) => makeSession(`session-${i}`, {
        name: `Work ${i}`, remoteId: i % 2 ? "Mac" : undefined,
      })),
    });
    vi.spyOn(api, "fetchState").mockResolvedValue(state);
    await renderApp();
    await dispatchOpenedStateEvent(latestEventSource(), state);
    await clickAndSettle(await screen.findByRole("button", { name: "Sessions" }));
    const surface = document.querySelector<HTMLElement>(".control-panel-section-sessions")!;
    expect(surface.querySelectorAll(".session-row-shell").length).toBeLessThanOrEqual(30);
    await choose(surface, "Host", "Mac");
    expect(surface.querySelectorAll(".session-row-shell").length).toBeLessThanOrEqual(30);
    expect(rowNames(surface).length).toBeGreaterThan(0);
    expect(rowNames(surface).every(name => Number(name?.split(" ")[1]) % 2 === 1)).toBe(true);
    fireEvent.change(within(surface).getByRole("searchbox", { name: "Search sessions" }), { target: { value: "Work 997" } });
    await settleAsyncUi();
    expect(rowNames(surface)).toEqual(["Work 997"]);
  });

  it.each(["docked", "standalone"])("scopes Project options to the selected host and falls back to All projects when excluded in the %s list", async kind => {
    vi.useFakeTimers();
    const state = makeStateResponse({
      revision: 1,
      orchestrators: [],
      workspaces: [],
      projects: [
        { id: "p-local", name: "LocalOnly", rootPath: "/local-only" },
        { id: "p-shared", name: "Shared", rootPath: "/shared" },
        { id: "p-mac-idle", name: "MacConfigured", rootPath: "/mac-configured", remoteId: "Mac" },
        { id: "p-mac-work", name: "MacWork", rootPath: "/mac-work", remoteId: "Mac" },
      ],
      preferences: { remotes: [remote("Mac"), remote("Offline", false)] },
      sessions: [
        makeSession("s-local", { name: "Local only session", projectId: "p-local" }),
        makeSession("s-local-child", {
          name: "Local child on Mac", projectId: "p-local", remoteId: "Mac", parentDelegationId: "delegation-1",
        }),
        makeSession("s-local-mirror", {
          name: "Local mirror on Mac", projectId: "p-local", remoteId: "Mac", mirroredDelegationChild: true,
        }),
        makeSession("s-shared-local", { name: "Shared on Local", projectId: "p-shared" }),
        makeSession("s-shared-mac", { name: "Shared on Mac", projectId: "p-shared", remoteId: "Mac" }),
        makeSession("s-mac", { name: "Mac work", projectId: "p-mac-work" }),
        makeSession("s-unknown", { name: "Unknown project on Mac", projectId: "missing-project", remoteId: "Mac" }),
      ],
    });
    const fetchStateSpy = vi.spyOn(api, "fetchState").mockResolvedValue(state);
    await renderApp();
    await dispatchOpenedStateEvent(latestEventSource(), state);
    await clickAndSettle(screen.getByRole("button", { name: "Sessions" }));
    const docked = document.querySelector<HTMLElement>(".control-panel-section-sessions")!;
    await choose(docked, "Project", "LocalOnly");
    if (kind === "standalone") {
      await choose(docked, "Host", "Local");
      await clickAndSettle(screen.getByRole("button", { name: "Open tab" }));
    }
    const surfaces = document.querySelectorAll<HTMLElement>(".control-panel-section-sessions");
    const surface = surfaces[surfaces.length - 1];
    const list = within(surface);

    expect(list.getByRole("combobox", { name: "Project" })).toHaveTextContent("LocalOnly");
    expect(await optionLabels(surface, "Project")).toEqual([
      "All projects", "LocalOnly", "Shared", "MacConfigured", "MacWork",
    ]);
    expect(rowNames(surface)).toEqual(["Local only session"]);

    const fetchCountBeforeHostChange = fetchStateSpy.mock.calls.length;
    const layoutCountBeforeHostChange = vi.mocked(api.fetchWorkspaceLayout).mock.calls.length;
    const layoutsCountBeforeHostChange = vi.mocked(api.fetchWorkspaceLayouts).mock.calls.length;
    await choose(surface, "Host", "Mac");
    expect(list.getByRole("combobox", { name: "Project" })).toHaveTextContent("All projects");
    expect(await optionLabels(surface, "Project")).toEqual([
      "All projects", "Shared", "MacConfigured", "MacWork",
    ]);
    expect(rowNames(surface).sort()).toEqual(["Mac work", "Shared on Mac", "Unknown project on Mac"]);
    expect(list.getByRole("button", { name: "No filter (3)" })).toBeVisible();

    await act(async () => {
      fireEvent.change(list.getByRole("searchbox", { name: "Search sessions" }), { target: { value: "Shared" } });
    });
    expect(rowNames(surface)).toEqual(["Shared on Mac"]);
    expect(list.getByText("1 matching session")).toBeVisible();
    await act(async () => {
      fireEvent.change(list.getByRole("searchbox", { name: "Search sessions" }), { target: { value: "" } });
    });
    expect(rowNames(surface).sort()).toEqual(["Mac work", "Shared on Mac", "Unknown project on Mac"]);

    await choose(surface, "Project", "MacWork");
    expect(rowNames(surface)).toEqual(["Mac work"]);

    await act(async () => {
      fireEvent.change(list.getByRole("searchbox", { name: "Search sessions" }), { target: { value: "Shared" } });
    });
    expect(rowNames(surface)).toEqual([]);
    await choose(surface, "Host", "Local");
    expect(list.getByRole("combobox", { name: "Project" })).toHaveTextContent("All projects");
    expect(await optionLabels(surface, "Project")).toEqual(["All projects", "LocalOnly", "Shared"]);
    expect(rowNames(surface)).toEqual(["Shared on Local"]);
    expect(list.getByText("1 matching session")).toBeVisible();
    await act(async () => {
      fireEvent.change(list.getByRole("searchbox", { name: "Search sessions" }), { target: { value: "" } });
    });
    expect(rowNames(surface).sort()).toEqual(["Local only session", "Shared on Local"]);

    await choose(surface, "Project", "Shared");
    expect(rowNames(surface)).toEqual(["Shared on Local"]);

    await choose(surface, "Host", "Mac");
    expect(list.getByRole("combobox", { name: "Project" })).toHaveTextContent("Shared");
    expect(rowNames(surface)).toEqual(["Shared on Mac"]);

    await choose(surface, "Host", "Offline");
    expect(list.getByRole("combobox", { name: "Project" })).toHaveTextContent("All projects");
    expect(await optionLabels(surface, "Project")).toEqual(["All projects"]);
    expect(rowNames(surface)).toEqual([]);
    expect(list.getByText("No sessions match this filter.")).toBeVisible();

    await choose(surface, "Host", "All hosts");
    expect(await optionLabels(surface, "Project")).toEqual([
      "All projects", "LocalOnly", "Shared", "MacConfigured", "MacWork",
    ]);
    expect(list.getByRole("combobox", { name: "Project" })).toHaveTextContent("Shared");
    expect(rowNames(surface).sort()).toEqual(["Shared on Local", "Shared on Mac"]);
    expect(fetchStateSpy.mock.calls.length).toBe(fetchCountBeforeHostChange);
    expect(vi.mocked(api.fetchWorkspaceLayout).mock.calls.length).toBe(layoutCountBeforeHostChange);
    expect(vi.mocked(api.fetchWorkspaceLayouts).mock.calls.length).toBe(layoutsCountBeforeHostChange);

    if (kind === "standalone") {
      expect(within(docked).getByRole("combobox", { name: "Host" })).toHaveTextContent("Local");
      expect(within(docked).getByRole("combobox", { name: "Project" })).toHaveTextContent("LocalOnly");
      expect(rowNames(docked)).toEqual(["Local only session"]);
    }
  });

  it("keeps Files, Git status, and Create Session project pickers unscoped by the Sessions host filter", async () => {
    vi.useFakeTimers();
    const state = makeStateResponse({
      revision: 1,
      orchestrators: [],
      workspaces: [],
      projects: [
        { id: "p-local", name: "LocalOnly", rootPath: "/local-only" },
        { id: "p-shared", name: "Shared", rootPath: "/shared" },
        { id: "p-mac", name: "MacWork", rootPath: "/mac-work", remoteId: "Mac" },
      ],
      preferences: { remotes: [remote("Mac")] },
      sessions: [
        makeSession("s-local", { name: "Local only session", projectId: "p-local" }),
        makeSession("s-shared-mac", { name: "Shared on Mac", projectId: "p-shared", remoteId: "Mac" }),
        makeSession("s-mac", { name: "Mac work", projectId: "p-mac" }),
      ],
    });
    vi.spyOn(api, "fetchState").mockResolvedValue(state);
    vi.spyOn(api, "fetchDirectory").mockResolvedValue({ path: "/local-only", name: "local-only", entries: [] });
    vi.spyOn(api, "fetchGitStatus").mockResolvedValue({
      workdir: "/local-only", repoRoot: "/local-only", files: [], ahead: 0, behind: 0, isClean: true,
    });
    await renderApp();
    await dispatchOpenedStateEvent(latestEventSource(), state);
    await clickAndSettle(screen.getByRole("button", { name: "Sessions" }));
    const sessionsPanel = document.querySelector<HTMLElement>(".control-panel-section-sessions")!;
    await choose(sessionsPanel, "Project", "LocalOnly");
    await choose(sessionsPanel, "Host", "Mac");

    expect(within(sessionsPanel).getByRole("combobox", { name: "Project" })).toHaveTextContent("All projects");
    expect(await optionLabels(sessionsPanel, "Project")).toEqual(["All projects", "Shared", "MacWork"]);
    expect(rowNames(sessionsPanel).sort()).toEqual(["Mac work", "Shared on Mac"]);

    await clickAndSettle(screen.getByRole("button", { name: "Files" }));
    const filesPanel = document.querySelector<HTMLElement>(".control-panel-section-files")!;
    expect(within(filesPanel).getByRole("combobox", { name: "Project" })).toHaveTextContent("LocalOnly");
    expect(await optionLabels(filesPanel, "Project")).toEqual(["All projects", "LocalOnly", "Shared", "MacWork"]);

    await clickAndSettle(screen.getByRole("button", { name: "Git status" }));
    const gitPanel = document.querySelector<HTMLElement>(".control-panel-section-git")!;
    expect(within(gitPanel).getByRole("combobox", { name: "Project" })).toHaveTextContent("LocalOnly");
    expect(await optionLabels(gitPanel, "Project")).toEqual(["All projects", "LocalOnly", "Shared", "MacWork"]);

    await clickAndSettle(screen.getByRole("button", { name: "Projects" }));
    const projectsPanel = document.querySelector<HTMLElement>(".project-list")!;
    expect(within(projectsPanel).getByText("LocalOnly")).toBeVisible();
    expect(within(projectsPanel).getByText("Shared")).toBeVisible();
    expect(within(projectsPanel).getByText("MacWork")).toBeVisible();

    await clickAndSettle(screen.getByRole("button", { name: "Sessions" }));
    await clickAndSettle(screen.getByRole("button", { name: "New" }));
    const dialog = screen.getByRole("dialog");
    expect(await optionLabels(dialog, "Project")).toEqual([
      "Default workspace", "LocalOnly", "Shared", "MacWork",
    ]);
  });
});
