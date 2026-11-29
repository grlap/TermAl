// Slash-palette state derivation for the session composer.
//
// What this file owns:
//   - The full slash-command and slash-choice taxonomy: the
//     `SLASH_COMMANDS` registry, per-agent static model options,
//     and the sandbox / approval / reasoning-effort / mode option
//     tables.
//   - The `SlashPaletteItem`, `SlashPaletteState`,
//     `SlashChoiceDefinition`, `SlashChoiceState`, `SlashCommandId`,
//     and `SessionModelChoice` types that describe the palette
//     surface.
//   - `buildSlashPaletteState` — the top-level resolver that turns a
//     (session, draft, agent-commands) triple into a rendered
//     palette state, including the "no session or no leading slash"
//     fast path, the empty-query session-command + agent-command
//     listing, and the per-command choice tabs (`/model`, `/mode`,
//     `/sandbox`, `/approvals`, `/effort`, `/fast`) plus the read-only
//     Codex MCP inventory (`/mcp [verbose]`).
//   - Per-agent choice builders (`sessionModeSlashState`,
//     `codexSandboxSlashState`, `codexApprovalSlashState`,
//     `codexReasoningEffortSlashState`, `claudeEffortSlashState`,
//     `sessionModelSlashState`) plus supporting pure helpers
//     (`matchSlashCommand`, `matchSlashChoice`, `makeSlashChoices`,
//     `matchAgentCommand`, `parseAgentCommandDraft`,
//     `ensureCurrentSessionModelChoice`,
//     `sessionModelChoicesForSlashCommand`,
//     `manualSessionModelSlashItem`,
//     `supportsLiveSessionModelOptions`,
//     `supportedCodexReasoningEfforts`,
//     `supportedClaudeEffortLevels`, …).
//
// What this file does NOT own:
//   - The palette UI — rendering lives in the `SessionComposer`
//     component in `./AgentSessionPanel.tsx`.
//   - The `isSpaceKey` keyboard helper — that remains in the
//     composer because only the composer consumes it.
//   - Session-model-option matching — that lives in
//     `../session-model-options` (imported).
//
// Split out of `ui/src/panels/AgentSessionPanel.tsx`. Same types,
// same constant values, same function bodies; consumers import
// directly from here.

import {
  codexFastCapability,
  matchingSessionModelOption,
} from "../session-model-options";
import type { SessionSummarySnapshot } from "../session-store";
import { KIMI_APPROVAL_OPTIONS, KIMI_MODE_OPTIONS, kimiModeHint } from "../kimi-settings-options";
import type {
  AgentCommand,
  ApprovalPolicy,
  ClaudeEffortLevel,
  CodexMcpServerStatus,
  CodexReasoningEffort,
  SandboxMode,
  Session,
  SessionSettingsField,
} from "../types";

export type SlashPaletteSession = Pick<
  SessionSummarySnapshot,
  | "approvalPolicy"
  | "agent"
  | "agentCommandsRevision"
  | "claudeApprovalMode"
  | "claudeEffort"
  | "codexFastMode"
  | "cursorMode"
  | "geminiApprovalMode"
  | "geminiReasoning"
  | "opencodeApprovalMode"
  | "opencodeCurrentEffort"
  | "opencodeCurrentMode"
  | "opencodeEffort"
  | "opencodeEffortOptions"
  | "kimiEffort"
  | "kimiApprovalMode"
  | "kimiMode"
  | "kimiCurrentMode"
  | "kimiCurrentEffort"
  | "kimiEffortOptions"
  | "opencodeMode"
  | "opencodeModeOptions"
  | "opencodeModel"
  | "id"
  | "model"
  | "modelOptions"
  | "reasoningEffort"
  | "sandboxMode"
  | "status"
  | "workdir"
>;

export const STATIC_MODEL_OPTIONS: Readonly<Record<Session["agent"], readonly SessionModelChoice[]>> = {
  Claude: [],
  Codex: [],
  Cursor: [{ detail: "Auto", label: "Auto", value: "auto" }],
  Gemini: [{ detail: "Auto", label: "Auto", value: "auto" }],
  OpenCode: [{ detail: "Auto", label: "Auto", value: "auto" }],
  Kimi: [{ detail: "Kimi configured model", label: "Auto", value: "auto" }],
};
export const SANDBOX_SLASH_OPTIONS = [
  { detail: "Write inside the workspace", label: "workspace-write", value: "workspace-write" },
  { detail: "Read without editing files", label: "read-only", value: "read-only" },
  { detail: "Allow unrestricted file access", label: "danger-full-access", value: "danger-full-access" },
] as const;
export const APPROVAL_POLICY_SLASH_OPTIONS = [
  { detail: "Use Codex's native never-ask policy", label: "never", value: "never" },
  { detail: "Let TermAl approve tool requests", label: "auto-approve", value: "auto-approve" },
  { detail: "Ask whenever a tool needs approval", label: "on-request", value: "on-request" },
  { detail: "Approve trusted commands, ask for the rest", label: "untrusted", value: "untrusted" },
  { detail: "Only ask after failures", label: "on-failure", value: "on-failure" },
] as const;
export const CODEX_REASONING_EFFORT_SLASH_OPTIONS = [
  { detail: "Disable reasoning for speed-sensitive turns", label: "none", value: "none" },
  { detail: "Use the lightest reasoning pass", label: "minimal", value: "minimal" },
  { detail: "Keep reasoning light", label: "low", value: "low" },
  { detail: "Use the standard reasoning depth", label: "medium", value: "medium" },
  { detail: "Use deeper reasoning for harder prompts", label: "high", value: "high" },
  { detail: "Use extra-high reasoning depth for complex problems", label: "xhigh", value: "xhigh" },
  { detail: "Use the maximum reasoning depth for the hardest problems", label: "max", value: "max" },
  { detail: "Use maximum reasoning with automatic task delegation", label: "ultra", value: "ultra" },
] as const;
export const CLAUDE_MODE_SLASH_OPTIONS = [
  { detail: "Ask before tool use", label: "ask", value: "ask" },
  { detail: "Continue through tool requests", label: "auto-approve", value: "auto-approve" },
  { detail: "Stay read-only and plan", label: "plan", value: "plan" },
] as const;
export const CLAUDE_EFFORT_SLASH_OPTIONS = [
  { detail: "Use Claude's default effort for this session", label: "default", value: "default" },
  { detail: "Keep reasoning light", label: "low", value: "low" },
  { detail: "Use the standard effort level", label: "medium", value: "medium" },
  { detail: "Use deeper reasoning for harder prompts", label: "high", value: "high" },
  { detail: "Use extra-high effort for the hardest prompts", label: "xhigh", value: "xhigh" },
  { detail: "Use the highest available effort", label: "max", value: "max" },
] as const;
export const CURSOR_MODE_SLASH_OPTIONS = [
  { detail: "Allow edits and auto-approve tools", label: "agent", value: "agent" },
  { detail: "Stay read-only and deny tools", label: "plan", value: "plan" },
  { detail: "Show approval cards before tools", label: "ask", value: "ask" },
] as const;
export const GEMINI_MODE_SLASH_OPTIONS = [
  { detail: "Ask before tool use", label: "default", value: "default" },
  { detail: "Auto-approve edit tools", label: "auto_edit", value: "auto_edit" },
  { detail: "Approve every tool", label: "yolo", value: "yolo" },
  { detail: "Stay read-only and plan", label: "plan", value: "plan" },
] as const;

export type SlashCommandId =
  | "model"
  | "mode"
  | "sandbox"
  | "approvals"
  | "effort"
  | "fast"
  | "mcp";

export const SLASH_COMMANDS: ReadonlyArray<{
  command: string;
  detail: string;
  id: SlashCommandId;
  label: string;
  supports: readonly Session["agent"][];
}> = [
  {
    command: "/model",
    detail: "Change the model for this session",
    id: "model",
    label: "/model",
    supports: ["Claude", "Codex", "Cursor", "Gemini", "OpenCode", "Kimi"],
  },
  {
    command: "/mode",
    detail: "Change the session mode for this agent",
    id: "mode",
    label: "/mode",
    supports: ["Claude", "Cursor", "Gemini", "OpenCode", "Kimi"],
  },
  {
    command: "/sandbox",
    detail: "Change Codex sandbox for the next prompt",
    id: "sandbox",
    label: "/sandbox",
    supports: ["Codex"],
  },
  {
    command: "/approvals",
    detail: "Change the session tool approval policy",
    id: "approvals",
    label: "/approvals",
    supports: ["Codex", "OpenCode", "Kimi"],
  },
  {
    command: "/effort",
    detail: "Change the effort for the next prompt",
    id: "effort",
    label: "/effort",
    supports: ["Claude", "Codex", "Gemini", "OpenCode", "Kimi"],
  },
  {
    command: "/fast",
    detail: "Toggle Codex Fast mode (1.5x speed, increased usage)",
    id: "fast",
    label: "/fast",
    supports: ["Codex"],
  },
  {
    command: "/mcp",
    detail: "Inspect Codex MCP servers, authentication, and tools",
    id: "mcp",
    label: "/mcp",
    supports: ["Codex"],
  },
] as const;

export type SessionModelChoice = {
  detail: string;
  label: string;
  value: string;
};

export type SlashPaletteItem =
  | {
      command: string;
      detail: string;
      key: string;
      kind: "command";
      label: string;
      sectionLabel?: string;
    }
  | {
      command: AgentCommand;
      detail: string;
      hasArguments: boolean;
      key: string;
      kind: "agent-command";
      label: string;
      name: string;
      sectionLabel?: string;
    }
  | {
      detail: string;
      field: SessionSettingsField;
      isCurrent: boolean;
      key: string;
      kind: "choice";
      label: string;
      sectionLabel?: string;
      value: string;
    };

export type SlashPaletteState =
  | {
      kind: "none";
    }
  | {
      defaultActiveIndex: number;
      emptyMessage: string;
      errorMessage?: string | null;
      hint: string;
      isRefreshing?: boolean;
      items: readonly SlashPaletteItem[];
      kind: "command";
      refreshActionLabel?: string;
      resetKey: string;
      statusText?: string;
      supportsRefresh?: boolean;
      title: string;
    }
  | {
      defaultActiveIndex: number;
      emptyMessage: string;
      errorMessage?: string | null;
      hint: string;
      isRefreshing: boolean;
      items: readonly SlashPaletteItem[];
      kind: "mcp";
      refreshActionLabel?: string;
      resetKey: string;
      servers: readonly CodexMcpServerStatus[];
      statusText?: string;
      supportsRefresh: boolean;
      title: string;
      verbose: boolean;
    }
  | {
      defaultActiveIndex: number;
      emptyMessage: string;
      errorMessage?: string | null;
      hint: string;
      isRefreshing: boolean;
      items: readonly SlashPaletteItem[];
      kind: "choice";
      requiresLiveRefresh: boolean;
      refreshActionLabel?: string;
      resetKey: string;
      supportsLiveRefresh: boolean;
      title: string;
    };

export type SlashChoiceDefinition = {
  detail: string;
  label: string;
  value: string;
};

export type SlashChoiceState = {
  emptyMessage: string;
  errorMessage?: string | null;
  hint: string;
  isRefreshing?: boolean;
  items: SlashPaletteItem[];
  requiresLiveRefresh?: boolean;
  refreshActionLabel?: string;
  supportsLiveRefresh?: boolean;
  title: string;
};

export type CodexMcpLoadStatus = "idle" | "loading" | "loaded" | "error";

export function formatSessionModelLabel(model: string): string {
  if (model === "auto") {
    return "Auto";
  }
  if (model === "default") {
    return "Default";
  }
  return model;
}

export const ALL_CODEX_REASONING_EFFORTS = CODEX_REASONING_EFFORT_SLASH_OPTIONS.map(
  (option) => option.value,
) as CodexReasoningEffort[];
export const DEFAULT_CLAUDE_EFFORT: ClaudeEffortLevel = "default";
export const FALLBACK_CLAUDE_EFFORTS = ["low", "medium", "high", "xhigh"] as ClaudeEffortLevel[];

export function codexReasoningEffortChoice(effort: CodexReasoningEffort) {
  return (
    CODEX_REASONING_EFFORT_SLASH_OPTIONS.find((option) => option.value === effort) ?? {
      detail: effort,
      label: effort,
      value: effort,
    }
  );
}

export function claudeEffortChoice(effort: ClaudeEffortLevel) {
  return (
    CLAUDE_EFFORT_SLASH_OPTIONS.find((option) => option.value === effort) ?? {
      detail: effort,
      label: effort,
      value: effort,
    }
  );
}

export function currentSessionModelCapabilities(session: SlashPaletteSession) {
  return matchingSessionModelOption(session.modelOptions, session.model);
}

export function supportedCodexReasoningEfforts(session: SlashPaletteSession) {
  const option = currentSessionModelCapabilities(session);
  return option?.supportedReasoningEfforts?.length
    ? option.supportedReasoningEfforts
    : ALL_CODEX_REASONING_EFFORTS;
}

export function defaultCodexReasoningEffort(session: SlashPaletteSession) {
  const option = currentSessionModelCapabilities(session);
  const supportedEfforts = supportedCodexReasoningEfforts(session);
  if (
    option?.defaultReasoningEffort &&
    supportedEfforts.includes(option.defaultReasoningEffort)
  ) {
    return option.defaultReasoningEffort;
  }

  return supportedEfforts[0] ?? "medium";
}

export function currentClaudeEffort(session: SlashPaletteSession): ClaudeEffortLevel {
  return session.claudeEffort ?? DEFAULT_CLAUDE_EFFORT;
}

export function supportedClaudeEffortLevels(session: SlashPaletteSession) {
  const option = currentSessionModelCapabilities(session);
  const currentEffort = currentClaudeEffort(session);
  if (option?.supportedClaudeEffortLevels?.length) {
    return option.supportedClaudeEffortLevels;
  }

  const supportsEffort = option?.badges?.includes("Effort") ?? false;
  if (!option || supportsEffort) {
    return currentEffort === "max"
      ? [...FALLBACK_CLAUDE_EFFORTS, "max"]
      : [...FALLBACK_CLAUDE_EFFORTS];
  }

  return currentEffort === "xhigh" || currentEffort === "max" ? [currentEffort] : [];
}

export function claudeEffortChoices(session: SlashPaletteSession): SlashChoiceDefinition[] {
  const currentModel = currentSessionModelCapabilities(session);
  const levels = supportedClaudeEffortLevels(session);
  return ([DEFAULT_CLAUDE_EFFORT, ...levels] as ClaudeEffortLevel[]).map((effort) => {
    const option = claudeEffortChoice(effort);
    return {
      detail:
        effort === DEFAULT_CLAUDE_EFFORT
          ? option.detail
          : currentModel
            ? `${option.detail} | ${currentModel.label}`
            : option.detail,
      label: option.label,
      value: option.value,
    };
  });
}

export function codexReasoningEffortChoices(session: SlashPaletteSession): SlashChoiceDefinition[] {
  const currentModel = currentSessionModelCapabilities(session);
  const defaultEffort = defaultCodexReasoningEffort(session);
  return supportedCodexReasoningEfforts(session).map((effort) => {
    const option = codexReasoningEffortChoice(effort);
    return {
      detail:
        defaultEffort === effort
          ? `${option.detail} | Default for ${currentModel?.label ?? "this model"}`
          : option.detail,
      label: option.label,
      value: option.value,
    };
  });
}

export function sessionModelChoiceDetail(
  option: NonNullable<Session["modelOptions"]>[number],
) {
  const detailParts = [];
  if (option.description) {
    detailParts.push(option.description);
  }
  if (option.badges?.length) {
    detailParts.push(option.badges.join(" | "));
  }
  if (option.supportedClaudeEffortLevels?.length) {
    detailParts.push(`Effort ${option.supportedClaudeEffortLevels.join(", ")}`);
  }
  if (option.supportedReasoningEfforts?.length) {
    const defaultEffort =
      option.defaultReasoningEffort &&
      option.supportedReasoningEfforts.includes(option.defaultReasoningEffort)
        ? option.defaultReasoningEffort
        : null;
    detailParts.push(
      defaultEffort
        ? `Reasoning ${option.supportedReasoningEfforts.join(", ")} | Default ${defaultEffort}`
        : `Reasoning ${option.supportedReasoningEfforts.join(", ")}`,
    );
  }

  return detailParts.join(" | ") || option.value;
}

export function slashCommandsForSession(session: SlashPaletteSession) {
  // Command discovery must not confuse an unloaded capability catalog with an
  // authoritative "unsupported" result. `/fast` opens a live catalog refresh
  // and explains the result; it does not disappear while support is unknown.
  return SLASH_COMMANDS.filter((command) => command.supports.includes(session.agent));
}

export function supportsAgentSlashCommands(_session: SlashPaletteSession): boolean {
  return true;
}

export function normalizedAgentCommandKind(command: AgentCommand) {
  return command.kind ?? "promptTemplate";
}

export function agentCommandLabel(command: AgentCommand) {
  return `/${command.name}`;
}

export function agentCommandHasArguments(command: AgentCommand) {
  return normalizedAgentCommandKind(command) === "nativeSlash"
    ? Boolean(command.argumentHint?.trim())
    : command.content.includes("$ARGUMENTS");
}

export function matchAgentCommand(command: AgentCommand, query: string) {
  if (query.length === 0) {
    return true;
  }

  const normalizedQuery = query.toLowerCase();
  return (
    command.name.toLowerCase().includes(normalizedQuery) ||
    command.description.toLowerCase().includes(normalizedQuery) ||
    command.source.toLowerCase().includes(normalizedQuery)
  );
}

export function parseAgentCommandDraft(draft: string) {
  const match = /^\/(\S+)(?:\s([\s\S]*))?$/.exec(draft);
  if (!match) {
    return null;
  }

  return {
    argumentsText: match[2] ?? "",
    commandName: match[1] ?? "",
  };
}

export function supportsLiveSessionModelOptions(session: SlashPaletteSession): boolean {
  return (
    session.agent === "Claude" ||
    session.agent === "Codex" ||
    session.agent === "Cursor" ||
    session.agent === "Gemini" ||
    session.agent === "OpenCode" ||
    session.agent === "Kimi"
  );
}

export function ensureCurrentSessionModelChoice(
  options: readonly SessionModelChoice[],
  currentModel: string,
): SessionModelChoice[] {
  if (options.some((option) => option.value === currentModel)) {
    return [...options];
  }

  return [
    {
      detail: currentModel,
      label: formatSessionModelLabel(currentModel),
      value: currentModel,
    },
    ...options,
  ];
}

export function sessionModelChoicesForSlashCommand(session: SlashPaletteSession): SessionModelChoice[] {
  const baseOptions =
    session.agent === "Claude" ||
    session.agent === "Codex" ||
    session.agent === "Cursor" ||
    session.agent === "Gemini" ||
    session.agent === "OpenCode" ||
    session.agent === "Kimi"
      ? session.modelOptions?.length
        ? session.modelOptions.map((option) => ({
            detail: sessionModelChoiceDetail(option),
            label: option.label,
            value: option.value,
          }))
        : STATIC_MODEL_OPTIONS[session.agent]
      : STATIC_MODEL_OPTIONS[session.agent];

  const currentModel =
    session.agent === "OpenCode" ? (session.opencodeModel ?? "auto") : session.model;
  const options =
    session.agent === "OpenCode" && !baseOptions.some((option) => option.value === "auto")
      ? [{ detail: "Let OpenCode choose", label: "Auto", value: "auto" }, ...baseOptions]
      : baseOptions;
  return ensureCurrentSessionModelChoice(options, currentModel);
}

export function manualSessionModelSlashItem(
  options: readonly SessionModelChoice[],
  session: SlashPaletteSession,
  rawQuery: string,
): SlashPaletteItem | null {
  if (session.agent === "OpenCode") {
    return null;
  }
  const trimmedQuery = rawQuery.trim();
  if (!trimmedQuery) {
    return null;
  }

  const normalizedQuery = trimmedQuery.toLowerCase();
  const hasExactMatch = options.some(
    (option) =>
      option.value.toLowerCase() === normalizedQuery ||
      option.label.toLowerCase() === normalizedQuery,
  );
  if (hasExactMatch || normalizedQuery === session.model.toLowerCase()) {
    return null;
  }
  const detail =
    (session.modelOptions?.length ?? 0) > 0
      ? `${trimmedQuery} is not in the current live model list. TermAl will still try it on the next prompt.`
      : `Apply ${trimmedQuery} to this ${session.agent} session while the live model list is still loading.`;

  return {
    detail,
    field: "model",
    isCurrent: false,
    key: `model:custom:${trimmedQuery}`,
    kind: "choice",
    label: `Use "${trimmedQuery}"`,
    value: trimmedQuery,
  };
}

export function matchSlashCommand(commandLabel: string, query: string) {
  return commandLabel.slice(1).toLowerCase().includes(query);
}

export function matchSlashChoice(choice: SlashChoiceDefinition, query: string) {
  if (query.length === 0) {
    return true;
  }

  const normalizedQuery = query.toLowerCase();
  return (
    choice.label.toLowerCase().includes(normalizedQuery) ||
    choice.value.toLowerCase().includes(normalizedQuery) ||
    choice.detail.toLowerCase().includes(normalizedQuery)
  );
}

export function makeSlashChoices(
  definitions: readonly SlashChoiceDefinition[],
  field: SessionSettingsField,
  currentValue: string,
  query: string,
) {
  return definitions
    .filter((choice) => matchSlashChoice(choice, query))
    .map<SlashPaletteItem>((choice) => ({
      detail: choice.detail,
      field,
      isCurrent: choice.value === currentValue,
      key: `${field}:${choice.value}`,
      kind: "choice",
      label: choice.label,
      value: choice.value,
    }));
}

export function sessionModeSlashState(session: SlashPaletteSession, query: string): SlashChoiceState | null {
  switch (session.agent) {
    case "Claude": {
      const currentMode = session.claudeApprovalMode ?? "ask";
      return {
        emptyMessage: `No Claude modes match "${query}".`,
        hint: "Enter to apply a Claude mode to this session.",
        items: makeSlashChoices(
          CLAUDE_MODE_SLASH_OPTIONS,
          "claudeApprovalMode",
          currentMode,
          query,
        ),
        title: "Claude modes",
      };
    }
    case "Cursor": {
      const currentMode = session.cursorMode ?? "agent";
      return {
        emptyMessage: `No Cursor modes match "${query}".`,
        hint: "Enter to apply a live Cursor mode.",
        items: makeSlashChoices(CURSOR_MODE_SLASH_OPTIONS, "cursorMode", currentMode, query),
        title: "Cursor modes",
      };
    }
    case "Gemini": {
      const currentMode = session.geminiApprovalMode ?? "default";
      return {
        emptyMessage: `No Gemini modes match "${query}".`,
        hint: "Enter to apply a Gemini approval mode.",
        items: makeSlashChoices(
          GEMINI_MODE_SLASH_OPTIONS,
          "geminiApprovalMode",
          currentMode,
          query,
        ),
        title: "Gemini modes",
      };
    }
    case "OpenCode": {
      const currentMode = session.opencodeMode ?? "auto";
      const definitions: SlashChoiceDefinition[] = [
        { detail: "Let OpenCode choose", label: "Auto", value: "auto" },
        ...(session.opencodeModeOptions ?? [])
          .filter((option) => option.value !== "auto")
          .map((option) => ({
            detail: option.description ?? option.label,
            label: option.label,
            value: option.value,
          })),
      ];
      return {
        emptyMessage: `No OpenCode modes match "${query}".`,
        hint: "Enter to select an OpenCode session mode.",
        items: makeSlashChoices(definitions, "opencodeMode", currentMode, query),
        title: "OpenCode modes",
      };
    }
    case "Kimi": {
      const busy = ["active", "approval", "stopping"].includes(session.status);
      return {
        emptyMessage: busy ? "Stop the Kimi turn before changing its mode." : `No Kimi modes match "${query}".`,
        hint: kimiModeHint(session.kimiMode ?? "default"),
        items: busy ? [] : makeSlashChoices(KIMI_MODE_OPTIONS, "kimiMode", session.kimiMode ?? "default", query),
        title: "Kimi modes",
      };
    }
    case "Codex":
      return null;
  }
}

export function codexSandboxSlashState(query: string, currentValue: SandboxMode): SlashChoiceState {
  return {
    emptyMessage: `No sandbox modes match "${query}".`,
    hint: "Enter to set the next Codex prompt sandbox.",
    items: makeSlashChoices(SANDBOX_SLASH_OPTIONS, "sandboxMode", currentValue, query),
    title: "Codex sandbox",
  };
}

export function codexApprovalSlashState(query: string, currentValue: ApprovalPolicy): SlashChoiceState {
  return {
    emptyMessage: `No approval policies match "${query}".`,
    hint: "Enter to set the next Codex prompt approval policy.",
    items: makeSlashChoices(APPROVAL_POLICY_SLASH_OPTIONS, "approvalPolicy", currentValue, query),
    title: "Codex approvals",
  };
}

export function kimiApprovalSlashState(session: SlashPaletteSession, query: string): SlashChoiceState {
  const busy = ["active", "approval", "stopping"].includes(session.status);
  return {
    emptyMessage: busy ? "Stop the Kimi turn before changing approvals." : `No Kimi approval policies match "${query}".`,
    hint: `TermAl approvals apply only to requests from Kimi; questions and plans remain interactive. ${kimiModeHint(session.kimiMode ?? "default")}`,
    items: busy ? [] : makeSlashChoices(KIMI_APPROVAL_OPTIONS, "kimiApprovalMode", session.kimiApprovalMode ?? "ask", query),
    title: "Kimi approvals",
  };
}

export function opencodeApprovalSlashState(session: SlashPaletteSession, query: string): SlashChoiceState {
  if (["active", "approval", "stopping"].includes(session.status)) {
    return {
      emptyMessage: "Stop the current turn before changing OpenCode approvals.",
      hint: "Human questions remain interactive.",
      items: [],
      title: "OpenCode approvals",
    };
  }
  return {
    emptyMessage: `No OpenCode approval policies match "${query}".`,
    hint: "Stop the current turn before changing approvals. Human questions stay interactive.",
    items: makeSlashChoices([
      { label: "Ask", value: "ask", detail: "Show tool permission requests" },
      { label: "Auto-approve", value: "auto-approve", detail: "Approve each tool request once" },
    ], "opencodeApprovalMode", session.opencodeApprovalMode ?? "ask", query),
    title: "OpenCode approvals",
  };
}

export function codexReasoningEffortSlashState(session: SlashPaletteSession, query: string): SlashChoiceState {
  const currentValue = session.reasoningEffort ?? defaultCodexReasoningEffort(session);
  const currentModel = currentSessionModelCapabilities(session);
  const currentModelSupportHint = currentModel?.supportedReasoningEfforts?.length
    ? ` ${currentModel.label} supports ${currentModel.supportedReasoningEfforts.join(", ")}.`
    : "";
  return {
    emptyMessage: `No reasoning effort options match "${query}".`,
    hint: `Enter to set the next Codex prompt reasoning effort.${currentModelSupportHint}`,
    items: makeSlashChoices(codexReasoningEffortChoices(session), "reasoningEffort", currentValue, query),
    title: "Codex reasoning effort",
  };
}

export function codexFastSlashState(
  session: SlashPaletteSession,
  query: string,
  isRefreshingModelOptions = false,
  modelOptionsError: string | null = null,
): SlashChoiceState {
  const capability = codexFastCapability(session);
  const fastTier = capability.status === "supported" ? capability.tier : null;
  const standardChoice: SlashChoiceDefinition = {
    detail: "Use the standard Codex service tier",
    label: "Standard",
    value: "off",
  };
  const fastChoice: SlashChoiceDefinition = {
    detail: fastTier?.description ?? "1.5x speed, increased usage",
    label: fastTier?.label ?? "Fast",
    value: "on",
  };
  const choices: SlashChoiceDefinition[] =
    capability.status === "supported"
      ? [standardChoice, fastChoice]
      : session.codexFastMode
        ? capability.status === "unknown"
          ? [standardChoice, fastChoice]
          : [standardChoice]
        : [];
  const hasSettledUnknownCapability =
    capability.status === "unknown" &&
    session.modelOptions !== undefined &&
    !isRefreshingModelOptions &&
    !modelOptionsError;
  const items = makeSlashChoices(
    choices,
    "codexFastMode",
    session.codexFastMode ? "on" : "off",
    query,
  );
  const hasQueryMismatch =
    query.length > 0 && choices.length > 0 && items.length === 0;
  const emptyMessage = hasQueryMismatch
    ? `No Codex speed options match "${query}".`
    : capability.status === "unknown"
      ? isRefreshingModelOptions
        ? `Loading Fast availability for ${session.model}.`
        : modelOptionsError
          ? `Fast availability for ${session.model} could not be loaded.`
          : hasSettledUnknownCapability
            ? `Codex did not report Fast availability for ${session.model}.`
            : `Fast availability for ${session.model} has not loaded yet.`
      : capability.status === "unsupported"
        ? `Fast mode is not available for ${session.model}.`
        : `No Codex speed options match "${query}".`;
  const hint =
    capability.status === "unknown"
      ? isRefreshingModelOptions
        ? "Waiting for Codex's live model catalog."
        : "Refresh the live model catalog to check Fast support."
      : capability.status === "unsupported"
        ? "The active Codex model catalog does not advertise Fast mode."
        : "Enter to choose Standard or Fast for this Codex session.";
  return {
    emptyMessage,
    errorMessage: capability.status === "unknown" ? modelOptionsError : null,
    hint,
    isRefreshing: capability.status === "unknown" && isRefreshingModelOptions,
    items,
    requiresLiveRefresh: capability.status === "unknown",
    refreshActionLabel: modelOptionsError || hasSettledUnknownCapability
      ? "Retry live models"
      : "Refresh live models",
    supportsLiveRefresh: true,
    title: "Codex response speed",
  };
}

export function codexMcpSlashState(
  session: SlashPaletteSession,
  rawQuery: string,
  servers: readonly CodexMcpServerStatus[],
  loadStatus: CodexMcpLoadStatus,
  loadError: string | null,
): Extract<SlashPaletteState, { kind: "mcp" }> {
  const normalizedQuery = rawQuery.trim().toLowerCase();
  const verbose = normalizedQuery === "verbose";
  const hasValidQuery = normalizedQuery.length === 0 || verbose;
  const isRefreshing = hasValidQuery && loadStatus === "loading";
  const hasLoaded = hasValidQuery && loadStatus === "loaded";
  const statusText = !hasValidQuery
    ? undefined
    : isRefreshing
      ? "Loading Codex MCP servers..."
      : hasLoaded
        ? `${servers.length} MCP server${servers.length === 1 ? "" : "s"} configured.`
        : loadStatus === "idle"
          ? "Load MCP status from the active Codex app-server."
          : undefined;

  return {
    defaultActiveIndex: 0,
    emptyMessage: !hasValidQuery
      ? "Usage: /mcp [verbose]"
      : isRefreshing
        ? "Codex MCP servers will appear here when loading completes."
        : hasLoaded
          ? "No MCP servers are configured in Codex."
          : loadStatus === "error"
            ? "Codex MCP status could not be loaded."
            : "Open /mcp to load the configured MCP servers.",
    errorMessage: hasValidQuery ? loadError : null,
    hint: !hasValidQuery
      ? "Use /mcp or /mcp verbose."
      : verbose
        ? "Detailed view includes every tool name and description. Esc clears the command line."
        : "Use /mcp verbose to inspect individual tools. Esc clears the command line.",
    isRefreshing,
    items: [],
    kind: "mcp",
    refreshActionLabel:
      loadStatus === "error"
        ? "Retry MCP status"
        : hasLoaded
          ? "Refresh MCP status"
          : "Load MCP status",
    resetKey: `mcp:${session.id}:${normalizedQuery}:${loadStatus}:${servers
      .map((server) => `${server.name}:${server.authStatus}:${server.tools.length}`)
      .join("|")}:${loadError ?? ""}`,
    servers: hasValidQuery ? servers : [],
    statusText,
    supportsRefresh: hasValidQuery,
    title: verbose ? "Codex MCP servers — verbose" : "Codex MCP servers",
    verbose,
  };
}

export function claudeEffortSlashState(session: SlashPaletteSession, query: string): SlashChoiceState {
  const currentValue = currentClaudeEffort(session);
  const currentModel = currentSessionModelCapabilities(session);
  const supportedEfforts = supportedClaudeEffortLevels(session);
  const currentModelSupportHint = supportedEfforts.length
    ? ` ${currentModel?.label ?? "This model"} supports ${supportedEfforts.join(", ")}.`
    : "";
  return {
    emptyMessage: `No Claude effort options match "${query}".`,
    hint: `Enter to restart Claude with a different effort on the next prompt.${currentModelSupportHint}`,
    items: makeSlashChoices(claudeEffortChoices(session), "claudeEffort", currentValue, query),
    title: "Claude effort",
  };
}

export function opencodeEffortSlashState(
  session: SlashPaletteSession,
  query: string,
): SlashChoiceState {
  const currentValue = session.opencodeEffort ?? "auto";
  const definitions: SlashChoiceDefinition[] = [
    {
      detail: "Use OpenCode's default variant for the selected model",
      label: "Auto",
      value: "auto",
    },
    ...(session.opencodeEffortOptions ?? [])
      .filter((option) => option.value !== "auto")
      .map((option) => ({
        detail: option.description ?? option.label,
        label: option.label,
        value: option.value,
      })),
  ];
  return {
    emptyMessage: `No OpenCode reasoning variants match "${query}".`,
    hint: "Enter to select a model-specific OpenCode reasoning variant.",
    items: makeSlashChoices(definitions, "opencodeEffort", currentValue, query),
    title: "OpenCode reasoning variants",
  };
}

function geminiEffortSlashState(
  session: SlashPaletteSession,
  query: string,
  isRefreshing: boolean,
  errorMessage: string | null,
): SlashChoiceState {
  const title = "Gemini reasoning effort";
  if (session.status === "active" || session.status === "approval" || session.status === "stopping") {
    return { title, items: [], emptyMessage: "Change Gemini reasoning effort between turns.", hint: "" };
  }
  const reasoning = session.geminiReasoning;
  const options = reasoning?.options ?? [];
  const selected = reasoning?.requested ?? reasoning?.inherited ?? "auto";
  const reset = options.some(option => option.value === "auto" || option.value === "default");
  const definitions = options.filter(option => option.value !== "auto" && option.value !== "default")
    .map(option => ({ value: option.value, label: option.label, detail: option.description ?? "" }));
  if (options.length || selected !== "auto") {
    definitions.unshift({
      value: "auto", label: reset ? "Provider default" : "Keep current provider setting",
      detail: "Clear the selected reasoning effort",
    });
  }
  return {
    title, isRefreshing, errorMessage,
    supportsLiveRefresh: true,
    requiresLiveRefresh: !reasoning?.catalogObserved && options.length === 0,
    refreshActionLabel: "Refresh reasoning choices",
    hint: "Choose the reasoning effort for the next Gemini prompt.",
    emptyMessage: options.length ? `No Gemini reasoning efforts match "${query}".`
      : isRefreshing ? "Loading Gemini reasoning choices…"
      : "Gemini has not reported reasoning choices for this model.",
    items: makeSlashChoices(definitions, "geminiEffort", selected, query),
  };
}

export function kimiEffortSlashState(session: SlashPaletteSession, query: string): SlashChoiceState {
  const busy = session.status === "active" || session.status === "approval" || session.status === "stopping";
  const unavailable = session.kimiEffort && !(session.kimiEffortOptions ?? [])
    .some(option => option.value === session.kimiEffort);
  const currentLabel = session.kimiCurrentEffort ? `CLI current (${session.kimiCurrentEffort})` : "CLI current";
  return {
    title: "Kimi reasoning effort",
    emptyMessage: busy ? "Stop the Kimi turn before changing reasoning effort."
      : `No Kimi reasoning efforts match "${query}". Refresh models in Prompt settings for new choices.`,
    hint: unavailable
      ? `Saved effort "${session.kimiEffort}" is unavailable. Choose a supported effort or CLI current before prompting.`
      : "Choose an advertised thinking effort for the next prompt.",
    items: busy ? [] : makeSlashChoices(
      [{ value: "auto", label: currentLabel, detail: "Clear the explicit request; keep the CLI's current effort" },
      ...(session.kimiEffortOptions ?? []).filter(option => option.value !== "auto").map(option => ({
        value: option.value, label: option.label, detail: option.description ?? option.label,
      }))], "kimiEffort", session.kimiEffort ?? "auto", query,
    ),
  };
}

export function sessionModelSlashState(
  session: SlashPaletteSession,
  query: string,
  rawQuery: string,
  isRefreshingModelOptions: boolean,
  modelOptionsError: string | null,
): SlashChoiceState {
  const supportsLiveRefresh = supportsLiveSessionModelOptions(session);
  const hasLiveModelList = (session.modelOptions?.length ?? 0) > 0;
  const sessionModelChoices = sessionModelChoicesForSlashCommand(session);
  const selectedModel =
    session.agent === "OpenCode" ? (session.opencodeModel ?? "auto") : session.model;
  const items = sessionModelChoices
    .filter((option) =>
      query.length === 0
        ? true
        : option.label.toLowerCase().includes(query) ||
          option.value.toLowerCase().includes(query) ||
          option.detail.toLowerCase().includes(query),
    )
    .map<SlashPaletteItem>((option) => ({
      detail: option.detail,
      field: "model",
      isCurrent: option.value === selectedModel,
      key: `model:${option.value}`,
      kind: "choice",
      label: option.label,
      value: option.value,
    }));
  const manualItem = manualSessionModelSlashItem(sessionModelChoices, session, rawQuery);
  if (manualItem) {
    items.unshift(manualItem);
  }

  let hint =
    session.agent === "OpenCode"
      ? "Enter to select one of OpenCode's live model options. Esc clears the command line."
      : "Enter to apply a model. Type a full model id to apply it manually. Esc clears the command line.";
  if (supportsLiveRefresh && !hasLiveModelList) {
    hint = isRefreshingModelOptions
      ? `Loading ${session.agent}'s live model list for this session.`
      : modelOptionsError
        ? `Could not load ${session.agent}'s live model list. Retry to fetch the full list.`
        : session.agent === "OpenCode"
          ? "Fetching OpenCode's live model list for this session."
          : `Fetching ${session.agent}'s live model list for this session. You can still type a full model id manually.`;
  }

  return {
    emptyMessage:
      query.length > 0
        ? `No ${session.agent} models match "${query}".`
        : `No ${session.agent} models are available right now.`,
    errorMessage: modelOptionsError,
    hint,
    isRefreshing: isRefreshingModelOptions,
    items,
    refreshActionLabel: modelOptionsError ? "Retry live models" : "Refresh live models",
    supportsLiveRefresh,
    title: `${session.agent} models`,
  };
}

export function buildSlashPaletteState(
  session: SlashPaletteSession | null,
  draft: string,
  isRefreshingModelOptions: boolean,
  modelOptionsError: string | null,
  agentCommands: readonly AgentCommand[],
  hasLoadedAgentCommands: boolean,
  isRefreshingAgentCommands: boolean,
  agentCommandsError: string | null,
  codexMcpServers: readonly CodexMcpServerStatus[],
  codexMcpLoadStatus: CodexMcpLoadStatus,
  codexMcpError: string | null,
): SlashPaletteState {
  if (!session || !draft.startsWith("/")) {
    return { kind: "none" };
  }

  const commandMatch = /^\/(\S*)(?:\s+(.*))?$/.exec(draft);
  if (!commandMatch) {
    return { kind: "none" };
  }

  const commandQuery = (commandMatch[1] ?? "").toLowerCase();
  const optionQuery = (commandMatch[2] ?? "").trim().toLowerCase();
  const rawOptionQuery = (commandMatch[2] ?? "").trim();
  const availableCommands = slashCommandsForSession(session);
  const activeCommand =
    commandQuery.length === 0
      ? null
      : (availableCommands.find((command) => command.label.slice(1).toLowerCase() === commandQuery) ??
          null);

  if (!activeCommand) {
    const supportsAgentCommands = supportsAgentSlashCommands(session);
    const agentCommandItems = supportsAgentCommands
      ? agentCommands
          .filter((command) => matchAgentCommand(command, commandQuery))
          .map<SlashPaletteItem>((command, index) => ({
            command,
            detail: command.description || command.source,
            hasArguments: agentCommandHasArguments(command),
            key: `agent:${command.name}`,
            kind: "agent-command",
            label: agentCommandLabel(command),
            name: command.name,
            sectionLabel: index === 0 ? "Agent Commands" : undefined,
          }))
      : [];
    const sessionCommandItems = availableCommands
      .filter((item) => (commandQuery.length === 0 ? true : matchSlashCommand(item.label, commandQuery)))
      .map<SlashPaletteItem>((item, index) => ({
        command: item.command,
        detail: item.detail,
        key: item.command,
        kind: "command",
        label: item.label,
        sectionLabel: index === 0 ? "Session Controls" : undefined,
      }));
    const items = [...agentCommandItems, ...sessionCommandItems];
    const commandSourceLabel =
      session.agent === "Claude"
        ? "Claude slash commands for this session."
        : "project agent commands from .claude/commands.";
    const statusText = supportsAgentCommands
      ? isRefreshingAgentCommands
        ? `Loading ${commandSourceLabel}`
        : !hasLoadedAgentCommands
          ? `Load ${commandSourceLabel}`
          : agentCommands.length === 0
            ? session.agent === "Claude"
              ? "No Claude slash commands are available for this session."
              : "No project agent commands found in .claude/commands."
            : undefined
      : undefined;

    return {
      defaultActiveIndex: 0,
      emptyMessage: `No slash commands match "/${commandQuery}".`,
      errorMessage: agentCommandsError,
      hint: supportsAgentCommands
        ? "Enter to expand a session control or run an agent command. Esc clears the command line."
        : "Enter to expand a session command. Esc clears the command line.",
      isRefreshing: isRefreshingAgentCommands,
      items,
      kind: "command",
      refreshActionLabel: supportsAgentCommands
        ? agentCommandsError
          ? "Retry agent commands"
          : hasLoadedAgentCommands
            ? "Refresh agent commands"
            : "Load agent commands"
        : undefined,
      resetKey: `command:${session.id}:${commandQuery}:${items.map((item) => item.key).join("|")}:${agentCommandsError ?? ""}:${isRefreshingAgentCommands ? "loading" : hasLoadedAgentCommands ? "loaded" : "idle"}`,
      statusText,
      supportsRefresh: supportsAgentCommands,
      title: "Slash commands",
    };
  }

  if (activeCommand.id === "mcp") {
    return session.agent === "Codex"
      ? codexMcpSlashState(
          session,
          rawOptionQuery,
          codexMcpServers,
          codexMcpLoadStatus,
          codexMcpError,
        )
      : {
          defaultActiveIndex: 0,
          emptyMessage: "/mcp is only available for Codex sessions.",
          hint: "Choose a different slash command for this session.",
          items: [],
          kind: "command",
          resetKey: `command:${commandQuery}`,
          title: "Slash commands",
        };
  }

  const choiceState =
    activeCommand.id === "model"
      ? sessionModelSlashState(
          session,
          optionQuery,
          rawOptionQuery,
          isRefreshingModelOptions,
          modelOptionsError,
        )
      : activeCommand.id === "mode"
        ? sessionModeSlashState(session, rawOptionQuery)
        : activeCommand.id === "sandbox"
          ? session.agent === "Codex"
            ? codexSandboxSlashState(rawOptionQuery, session.sandboxMode ?? "workspace-write")
            : null
          : activeCommand.id === "approvals"
            ? session.agent === "Codex"
              ? codexApprovalSlashState(rawOptionQuery, session.approvalPolicy ?? "never")
              : session.agent === "OpenCode"
                ? opencodeApprovalSlashState(session, rawOptionQuery)
                : session.agent === "Kimi" ? kimiApprovalSlashState(session, rawOptionQuery) : null
            : activeCommand.id === "effort"
              ? session.agent === "Codex"
                ? codexReasoningEffortSlashState(session, rawOptionQuery)
                : session.agent === "Claude"
                  ? claudeEffortSlashState(session, rawOptionQuery)
                  : session.agent === "OpenCode"
                    ? opencodeEffortSlashState(session, rawOptionQuery)
                    : session.agent === "Kimi"
                      ? kimiEffortSlashState(session, rawOptionQuery)
                      : session.agent === "Gemini"
                        ? geminiEffortSlashState(session, rawOptionQuery, isRefreshingModelOptions, modelOptionsError)
                        : null
              : activeCommand.id === "fast"
                ? session.agent === "Codex"
                  ? codexFastSlashState(
                      session,
                      rawOptionQuery,
                      isRefreshingModelOptions,
                      modelOptionsError,
                    )
                  : null
                : null;

  if (!choiceState) {
    return {
      defaultActiveIndex: 0,
      emptyMessage: `${activeCommand.label} is not available for ${session.agent}.`,
      hint: "Choose a different slash command for this session.",
      items: [],
      kind: "command",
      resetKey: `command:${commandQuery}`,
      title: "Slash commands",
    };
  }

  const defaultActiveIndex = Math.max(
    choiceState.items.findIndex((item) => item.kind === "choice" && item.isCurrent),
    0,
  );
  const currentChoiceKeys = choiceState.items
    .filter((item) => item.kind === "choice" && item.isCurrent)
    .map((item) => item.key)
    .join("|");

  return {
    defaultActiveIndex,
    emptyMessage: choiceState.emptyMessage,
    errorMessage: choiceState.errorMessage,
    hint: choiceState.hint,
    isRefreshing: choiceState.isRefreshing ?? false,
    items: choiceState.items,
    kind: "choice",
    requiresLiveRefresh: choiceState.requiresLiveRefresh ?? false,
    refreshActionLabel: choiceState.refreshActionLabel,
    resetKey: `${activeCommand.id}:${session.id}:${optionQuery}:${currentChoiceKeys}:${choiceState.items.map((item) => item.key).join("|")}:${choiceState.errorMessage ?? ""}:${choiceState.isRefreshing ? "loading" : "ready"}`,
    supportsLiveRefresh: choiceState.supportsLiveRefresh ?? false,
    title: choiceState.title,
  };
}
