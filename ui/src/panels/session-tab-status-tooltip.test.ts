import { describe, expect, it } from "vitest";

import { createBuiltinLocalRemote } from "../remotes";
import type { SessionSummarySnapshot } from "../session-store";
import type { Project, RemoteConfig } from "../types";
import {
  buildSessionTooltipRows,
  formatSessionTooltipLocationLabel,
} from "./session-tab-status-tooltip";

function createSessionSummary(
  overrides: Partial<SessionSummarySnapshot> = {},
): SessionSummarySnapshot {
  return {
    agent: "Codex",
    id: "session-1",
    model: "gpt-5.4",
    name: "Delegation",
    status: "idle",
    workdir: "C:\\repo",
    ...overrides,
  };
}

function createRemote(overrides: Partial<RemoteConfig> = {}): RemoteConfig {
  return {
    id: "ssh-lab",
    name: "SSH Lab",
    transport: "ssh",
    enabled: true,
    host: "lab.internal",
    port: 2222,
    user: "alice",
    ...overrides,
  };
}

function createProject(overrides: Partial<Project> = {}): Project {
  return {
    id: "project-1",
    name: "Project",
    rootPath: "C:\\repo",
    remoteId: "local",
    ...overrides,
  };
}

it("keeps a time-only response undated and omits Last response when there is none", () => {
  const lastResponse = (lastResponseTimestamp: string | null) =>
    buildSessionTooltipRows(
      createSessionSummary({ lastResponseTimestamp }),
      new Map(),
      new Map(),
    ).find((row) => row.key === "Last response");

  expect(lastResponse("13:17:18")?.value).toBe("13:17:18");
  expect(lastResponse(null)).toBeUndefined();
});

it("shows Gemini's reported level separately from a pending reasoning choice", () => {
  const session = createSessionSummary({
    agent: "Gemini",
    geminiReasoning: {
      current: "xhigh", requested: "low",
      options: [{ value: "xhigh", label: "Extra" }, { value: "low", label: "Low" }],
    },
  });
  const rows = buildSessionTooltipRows(session, new Map(), new Map());
  expect(rows).toContainEqual({ key: "Reasoning", value: "Extra" });
  expect(rows).toContainEqual({ key: "Requested reasoning", value: "Low" });
});

describe("session tab status tooltip location", () => {
  it("shows an explicit provider reset while Gemini still reports High", () => {
    const session = createSessionSummary({
      agent: "Gemini",
      geminiReasoning: { current: "high", requested: "auto", options: [{ value: "default", label: "Default" }] },
    });
    expect(buildSessionTooltipRows(session, new Map(), new Map())).toContainEqual({
      key: "Requested reasoning", value: "Provider default",
    });
  });

  const remoteLookup = new Map<string, RemoteConfig>([
    ["local", createBuiltinLocalRemote()],
    ["ssh-lab", createRemote()],
    ["ssh-build", createRemote({ id: "ssh-build", name: "Build Box", user: "builder" })],
  ]);

  it("prefers session remote ownership over local project ownership", () => {
    const session = createSessionSummary({
      projectId: "project-1",
      remoteId: "ssh-lab",
    });
    const projectLookup = new Map([["project-1", createProject()]]);

    expect(formatSessionTooltipLocationLabel(session, projectLookup, remoteLookup)).toBe(
      "SSH Lab (alice@lab.internal:2222)",
    );
  });

  it("uses session remote ownership for projectless remote proxy sessions", () => {
    const session = createSessionSummary({
      projectId: null,
      remoteId: "ssh-lab",
    });

    expect(formatSessionTooltipLocationLabel(session, new Map(), remoteLookup)).toBe(
      "SSH Lab (alice@lab.internal:2222)",
    );
  });

  it("uses session remote ownership when project metadata is missing", () => {
    const session = createSessionSummary({
      projectId: "missing-project",
      remoteId: "ssh-lab",
    });

    expect(formatSessionTooltipLocationLabel(session, new Map(), remoteLookup)).toBe(
      "SSH Lab (alice@lab.internal:2222)",
    );
  });

  it("keeps the missing-project label when no session remote owner is available", () => {
    const session = createSessionSummary({ projectId: "missing-project" });

    expect(formatSessionTooltipLocationLabel(session, new Map(), remoteLookup)).toBe(
      "Unknown (missing project)",
    );
  });

  it("reports a missing remote when the session owner is no longer configured", () => {
    const session = createSessionSummary({ remoteId: "ssh-removed" });

    expect(formatSessionTooltipLocationLabel(session, new Map(), remoteLookup)).toBe(
      "ssh-removed (missing remote)",
    );
  });

  it("falls back to missing-project when a blank session owner has no project metadata", () => {
    const session = createSessionSummary({
      projectId: "missing-project",
      remoteId: "",
    });

    expect(formatSessionTooltipLocationLabel(session, new Map(), remoteLookup)).toBe(
      "Unknown (missing project)",
    );
  });

  it("prefers a conflicting session remote owner over project ownership", () => {
    const session = createSessionSummary({
      projectId: "project-1",
      remoteId: "ssh-build",
    });
    const projectLookup = new Map([
      ["project-1", createProject({ remoteId: "ssh-lab" })],
    ]);

    expect(formatSessionTooltipLocationLabel(session, projectLookup, remoteLookup)).toBe(
      "Build Box (builder@lab.internal:2222)",
    );
  });

  it("shows OpenCode Auto variant and mode with their effective live values", () => {
    const session = createSessionSummary({
      agent: "OpenCode",
      model: "opencode/big-pickle",
      opencodeModel: "auto",
      opencodeEffort: "auto",
      opencodeCurrentEffort: "high",
      opencodeMode: "auto",
      opencodeCurrentMode: "build",
    });

    expect(buildSessionTooltipRows(session, new Map(), remoteLookup)).toContainEqual({
      key: "Variant",
      value: "Auto (High)",
    });
    expect(buildSessionTooltipRows(session, new Map(), remoteLookup)).toContainEqual({
      key: "Mode",
      value: "Auto (Build)",
    });
  });

  it("shows Codex Fast response speed", () => {
    expect(
      buildSessionTooltipRows(
        createSessionSummary({ codexFastMode: true }),
        new Map(),
        remoteLookup,
      ),
    ).toContainEqual({ key: "Speed", value: "Fast" });
  });

  it("shows a Role row when role is set and omits it when empty or unset", () => {
    const withRole = buildSessionTooltipRows(
      createSessionSummary({ role: "  Release Coordinator  " }),
      new Map(),
      remoteLookup,
    );
    expect(
      withRole.slice(0, 3).map(({ key, value }) => ({ key, value })),
    ).toEqual([
      { key: "Agent", value: "Codex" },
      { key: "Role", value: "Release Coordinator" },
      { key: "State", value: "Idle" },
    ]);

    for (const emptyRole of [undefined, null, "", "   "]) {
      const rows = buildSessionTooltipRows(
        createSessionSummary({ role: emptyRole }),
        new Map(),
        remoteLookup,
      );
      expect(rows.some((row) => row.key === "Role")).toBe(false);
    }
  });
});
