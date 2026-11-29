import { describe, expect, it } from "vitest";
import { buildSessionSettingsPayload } from "./app-session-settings-payload";
import type { Session } from "./types";

function makeSession(overrides: Partial<Session> = {}): Session {
  return {
    id: "session-1",
    name: "Session",
    emoji: "S",
    agent: "Codex",
    workdir: "/tmp",
    model: "gpt-5.4",
    status: "idle",
    preview: "Ready",
    messages: [],
    ...overrides,
  };
}

describe("app session settings payload helpers", () => {
  it("keeps Gemini reset values when another option has the same display label", () => {
    const session = makeSession({
      agent: "Gemini",
      modelOptions: [
        { value: "gemini-flash", label: "Auto" },
        { value: "AUTO", label: "Default" },
        { value: "DeFaUlT", label: "Provider choice" },
      ],
    });
    expect(buildSessionSettingsPayload(session, "model", "DeFaUlT")).toEqual({ model: "default" });
    expect(buildSessionSettingsPayload(session, "model", "AUTO")).toEqual({ model: "auto" });
    expect(buildSessionSettingsPayload(session, "model", "default")).toEqual({ model: "default" });
    expect(buildSessionSettingsPayload(session, "model", "auto")).toEqual({ model: "auto" });
  });

  it("builds full Codex payloads with normalized model-dependent defaults", () => {
    const session = makeSession({
      agent: "Codex",
      approvalPolicy: "on-request",
      reasoningEffort: "high",
      sandboxMode: "read-only",
    });

    expect(buildSessionSettingsPayload(session, "model", " gpt-5.5 ")).toEqual({
      model: "gpt-5.5",
      reasoningEffort: "high",
      sandboxMode: "read-only",
      approvalPolicy: "on-request",
    });
    expect(buildSessionSettingsPayload(session, "sandboxMode", "danger-full-access")).toEqual({
      reasoningEffort: "high",
      sandboxMode: "danger-full-access",
      approvalPolicy: "on-request",
    });
    expect(buildSessionSettingsPayload(session, "approvalPolicy", "never")).toEqual({
      reasoningEffort: "high",
      sandboxMode: "read-only",
      approvalPolicy: "never",
    });
    expect(buildSessionSettingsPayload(session, "reasoningEffort", "medium")).toEqual({
      reasoningEffort: "medium",
      sandboxMode: "read-only",
      approvalPolicy: "on-request",
    });
  });

  it("preserves Codex fallbacks and non-Codex-field quirk", () => {
    const session = makeSession({
      agent: "Codex",
      approvalPolicy: undefined,
      reasoningEffort: undefined,
      sandboxMode: undefined,
    });

    expect(buildSessionSettingsPayload(session, "claudeApprovalMode", "ask")).toEqual({
      reasoningEffort: "medium",
      sandboxMode: "workspace-write",
      approvalPolicy: "never",
    });
  });

  it("does not replay persisted Fast authority through unrelated or model edits", () => {
    const session = makeSession({ codexFastMode: true, modelOptions: undefined });
    expect(buildSessionSettingsPayload(session, "sandboxMode", "read-only")).toEqual({
      reasoningEffort: "medium",
      sandboxMode: "read-only",
      approvalPolicy: "never",
    });
    expect(buildSessionSettingsPayload(session, "model", "gpt-5.6-sol")).toEqual({
      model: "gpt-5.6-sol",
      reasoningEffort: "medium",
      sandboxMode: "workspace-write",
      approvalPolicy: "never",
    });
  });

  it("enables catalog-advertised Codex Fast mode and clears it on an unsupported model", () => {
    const session = makeSession({
      codexFastMode: true,
      model: "gpt-5.5",
      modelOptions: [
        {
          label: "GPT-5.5",
          value: "gpt-5.5",
          serviceTiers: [
            { id: "priority", label: "Fast", description: "1.5x speed, increased usage" },
          ],
        },
        { label: "GPT-5.4 mini", value: "gpt-5.4-mini" },
      ],
    });

    expect(buildSessionSettingsPayload(session, "codexFastMode", "on")).toMatchObject({
      codexFastMode: true,
    });
    expect(buildSessionSettingsPayload(session, "model", "gpt-5.4-mini")).not.toHaveProperty(
      "codexFastMode",
    );
    expect(buildSessionSettingsPayload(session, "model", "gpt-5.6-sol")).not.toHaveProperty(
      "codexFastMode",
    );
  });

  it("builds Cursor settings payloads only for supported fields", () => {
    const session = makeSession({ agent: "Cursor", model: "auto" });

    expect(buildSessionSettingsPayload(session, "model", "cursor-fast")).toEqual({
      model: "cursor-fast",
    });
    expect(buildSessionSettingsPayload(session, "cursorMode", "plan")).toEqual({
      cursorMode: "plan",
    });
    expect(buildSessionSettingsPayload(session, "claudeEffort", "high")).toBeNull();
  });

  it("builds Claude settings payloads only for supported fields", () => {
    const session = makeSession({ agent: "Claude", model: "default" });

    expect(buildSessionSettingsPayload(session, "model", "sonnet")).toEqual({
      model: "sonnet",
    });
    expect(buildSessionSettingsPayload(session, "claudeApprovalMode", "plan")).toEqual({
      claudeApprovalMode: "plan",
    });
    expect(buildSessionSettingsPayload(session, "claudeEffort", "max")).toEqual({
      claudeEffort: "max",
    });
    expect(buildSessionSettingsPayload(session, "cursorMode", "ask")).toBeNull();
  });

  it("builds Gemini settings payloads only for supported fields", () => {
    const session = makeSession({ agent: "Gemini", model: "auto" });

    expect(buildSessionSettingsPayload(session, "model", "gemini-2.5-pro")).toEqual({
      model: "gemini-2.5-pro",
    });
    expect(buildSessionSettingsPayload(session, "geminiApprovalMode", "yolo")).toEqual({
      geminiApprovalMode: "yolo",
    });
    expect(buildSessionSettingsPayload(session, "claudeApprovalMode", "ask")).toBeNull();
  });

  it("builds OpenCode model, reasoning-variant, and dynamic-mode payloads only", () => {
    const session = makeSession({
      agent: "OpenCode",
      model: "opencode/big-pickle",
      opencodeModel: "auto",
      opencodeEffort: "auto",
      opencodeMode: "auto",
    });

    expect(buildSessionSettingsPayload(session, "model", "openai/gpt-5.6-sol")).toEqual({
      model: "openai/gpt-5.6-sol",
    });
    expect(buildSessionSettingsPayload(session, "model", "auto")).toEqual({
      model: "auto",
    });
    expect(buildSessionSettingsPayload(session, "opencodeMode", "plan")).toEqual({
      opencodeMode: "plan",
    });
    expect(buildSessionSettingsPayload(session, "opencodeEffort", "high")).toEqual({
      opencodeEffort: "high",
    });
    expect(buildSessionSettingsPayload(session, "cursorMode", "ask")).toBeNull();
  });
});
