import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { createRef, useMemo, useState, type ComponentProps } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { AppDialogs } from "./AppDialogs";
import { useAppDialogState } from "./app-dialog-state";
import { SessionTabStatusTooltip } from "./panels/session-tab-status-tooltip";
import {
  APPROVAL_POLICY_OPTIONS,
  CLAUDE_APPROVAL_OPTIONS,
  CURSOR_MODE_OPTIONS,
  GEMINI_APPROVAL_OPTIONS,
  SANDBOX_MODE_OPTIONS,
} from "./preferences-panels";
import { type PreferencesTabId } from "./preferences/preferences-tabs";
import {
  DIAGRAM_LOOKS,
  DIAGRAM_PALETTES,
  MARKDOWN_STYLES,
  MARKDOWN_THEMES,
  STYLES,
  THEMES,
} from "./themes";
import type { ClaudeEffortLevel, CodexReasoningEffort, Session } from "./types";

vi.mock("./acceptance-settings-api", () => ({
  getAcceptancePolicy: vi.fn().mockResolvedValue({ available: false, readerKey: "test", error: "Policy unavailable" }),
  saveEvaluatorDefaults: vi.fn(), changeAcceptancePolicy: vi.fn(),
}));

type NavigatorWithUserAgentData = Navigator & {
  userAgentData?: { platform?: string };
};

it("keeps Kimi creation drafts local and resets both mode and approval after cancel", async () => {
  const props = createBaseProps({ isCreateSessionOpen: true, newSessionAgent: "Kimi", defaultKimiApprovalMode: "auto-approve" });
  const view = render(<AppDialogs {...props} />);
  expect(screen.getByRole("combobox", { name: "TermAl approvals" })).toHaveTextContent("Auto-approve");
  fireEvent.click(screen.getByRole("combobox", { name: "TermAl approvals" }));
  fireEvent.click(await screen.findByRole("option", { name: /^Ask$/ }));
  fireEvent.click(screen.getByRole("combobox", { name: "Kimi mode" }));
  fireEvent.click(await screen.findByRole("option", { name: /^Never ask/ }));
  expect(screen.getByText(/rarely or never asks TermAl/)).toBeInTheDocument();
  fireEvent.submit(screen.getByRole("combobox", { name: "Kimi mode" }).closest("form")!);
  expect(props.handleCreateSessionDialogSubmit).toHaveBeenCalledWith({ kimiApprovalMode: "ask", kimiMode: "auto" });
  expect(props.handleDefaultKimiApprovalModeChange).not.toHaveBeenCalled();
  expect(props.handleDefaultKimiEffortChange).not.toHaveBeenCalled();
  view.rerender(<AppDialogs {...props} isCreateSessionOpen={false} />);
  view.rerender(<AppDialogs {...props} />);
  expect(screen.getByRole("combobox", { name: "TermAl approvals" })).toHaveTextContent("Auto-approve");
  expect(screen.getByRole("combobox", { name: "Kimi mode" })).toHaveTextContent("Default");
});

it("keeps OpenCode creation approvals local to the dialog and resets them after cancel", async () => {
  const props = createBaseProps({ isCreateSessionOpen: true, newSessionAgent: "OpenCode" });
  const view = render(<AppDialogs {...props} />);
  fireEvent.click(screen.getByRole("combobox", { name: "OpenCode approvals" }));
  fireEvent.click(await screen.findByRole("option", { name: /^Auto-approve/ }));
  expect(props.handleDefaultOpenCodeApprovalModeChange).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
  expect(props.closeCreateSessionDialog).toHaveBeenCalledOnce();
  expect(props.handleCreateSessionDialogSubmit).not.toHaveBeenCalled();
  view.rerender(<AppDialogs {...props} isCreateSessionOpen={false} />);
  view.rerender(<AppDialogs {...props} />);
  expect(screen.getByRole("combobox", { name: "OpenCode approvals" })).toHaveTextContent("Ask");
  fireEvent.submit(screen.getByRole("combobox", { name: "OpenCode approvals" }).closest("form")!);
  expect(props.handleCreateSessionDialogSubmit).toHaveBeenCalledWith({ opencodeApprovalMode: "ask" });
  expect(props.handleDefaultOpenCodeApprovalModeChange).not.toHaveBeenCalled();
});

it("submits an OpenCode creation override without persisting the app default", async () => {
  const props = createBaseProps({ isCreateSessionOpen: true, newSessionAgent: "OpenCode" });
  render(<AppDialogs {...props} />);
  fireEvent.click(screen.getByRole("combobox", { name: "OpenCode approvals" }));
  fireEvent.click(await screen.findByRole("option", { name: /^Auto-approve/ }));
  fireEvent.submit(screen.getByRole("combobox", { name: "OpenCode approvals" }).closest("form")!);
  expect(props.handleCreateSessionDialogSubmit).toHaveBeenCalledWith({ opencodeApprovalMode: "auto-approve" });
  expect(props.handleDefaultOpenCodeApprovalModeChange).not.toHaveBeenCalled();
});

it("inherits the Gemini approval preference until the dialog submits a session override", async () => {
  const props = createBaseProps({ isCreateSessionOpen: true, newSessionAgent: "Gemini" });
  render(<AppDialogs {...props} />);
  const approvals = screen.getByRole("combobox", { name: "Gemini approvals" });
  expect(approvals).toHaveTextContent("Use host default");
  fireEvent.submit(approvals.closest("form")!);
  expect(props.handleCreateSessionDialogSubmit).toHaveBeenLastCalledWith({
    geminiApprovalMode: undefined,
  });

  fireEvent.click(approvals);
  fireEvent.click(await screen.findByRole("option", { name: /^default$/ }));
  fireEvent.submit(approvals.closest("form")!);
  expect(props.handleCreateSessionDialogSubmit).toHaveBeenLastCalledWith({
    geminiApprovalMode: "default",
  });
  expect(props.onChangeDefaultGeminiApprovalMode).not.toHaveBeenCalled();
});

function createBaseProps(
  overrides: Partial<ComponentProps<typeof AppDialogs>> = {},
): ComponentProps<typeof AppDialogs> {
  const defaultCodexReasoningEffort: CodexReasoningEffort = "medium";
  const defaultClaudeEffort: ClaudeEffortLevel = "default";
  const settingsTab: PreferencesTabId = "appearance";

  return {
    pendingKillSession: null,
    pendingKillPopoverRef: createRef(),
    pendingKillPopoverStyle: null,
    pendingKillConfirmButtonRef: createRef(),
    schedulePendingKillConfirmationClose: vi.fn(),
    clearPendingKillCloseTimeout: vi.fn(),
    closePendingKillConfirmation: vi.fn(),
    confirmKillSession: vi.fn(async () => {}),
    pendingSessionRenameSession: null,
    pendingSessionRenamePopoverRef: createRef(),
    pendingSessionRenameStyle: null,
    pendingSessionRenameInputRef: createRef(),
    pendingSessionRenameDraft: "",
    pendingSessionRoleDraft: "",
    pendingSessionRenameValue: "",
    isPendingSessionRenameCreating: false,
    isPendingSessionRenameSubmitting: false,
    isPendingSessionRenameKilling: false,
    schedulePendingSessionRenameClose: vi.fn(),
    clearPendingSessionRenameCloseTimeout: vi.fn(),
    closePendingSessionRename: vi.fn(),
    confirmSessionRename: vi.fn(async () => {}),
    setPendingSessionRenameDraft: vi.fn(),
    setPendingSessionRoleDraft: vi.fn(),
    handlePendingSessionRenameNew: vi.fn(async () => {}),
    handlePendingSessionRenameKill: vi.fn(async () => {}),
    requestError: null,
    isCreateSessionOpen: false,
    isCreating: false,
    closeCreateSessionDialog: vi.fn(),
    handleCreateSessionDialogSubmit: vi.fn(async () => {}),
    newSessionAgent: "Codex",
    onChangeNewSessionAgent: vi.fn(),
    defaultCodexModel: "default",
    handleDefaultCodexModelChange: vi.fn(),
    defaultCodexReasoningEffort,
    handleDefaultCodexReasoningEffortChange: vi.fn(),
    defaultClaudeModel: "default",
    handleDefaultClaudeModelChange: vi.fn(),
    defaultClaudeEffort,
    handleDefaultClaudeEffortChange: vi.fn(),
    defaultCursorModel: "default",
    handleDefaultCursorModelChange: vi.fn(),
    defaultCursorMode: CURSOR_MODE_OPTIONS[0].value,
    onChangeDefaultCursorMode: vi.fn(),
    defaultGeminiModel: "default",
    defaultGeminiEffort: "auto",
    handleDefaultGeminiEffortChange: vi.fn(),
    handleDefaultGeminiModelChange: vi.fn(),
    defaultKimiModel: "default",
    defaultKimiApprovalMode: "ask",
    defaultKimiEffort: "auto",
    handleDefaultKimiApprovalModeChange: vi.fn(),
    handleDefaultKimiEffortChange: vi.fn(),
    handleDefaultKimiModelChange: vi.fn(),
    defaultGeminiApprovalMode: GEMINI_APPROVAL_OPTIONS[0].value,
    onChangeDefaultGeminiApprovalMode: vi.fn(),
    defaultOpenCodeModel: "default",
    defaultOpenCodeApprovalMode: "ask",
    handleDefaultOpenCodeApprovalModeChange: vi.fn(),
    handleDefaultOpenCodeModelChange: vi.fn(),
    createSessionProjectId: "",
    createSessionProjectOptions: [{ label: "Current workspace", value: "" }],
    onChangeCreateSessionProjectId: vi.fn(),
    createSessionProjectHint: "Current workspace",
    createSessionProjectSelectionError: null,
    createSessionAgentReadiness: null,
    createSessionBlocked: false,
    isCreateProjectOpen: false,
    isCreatingProject: false,
    closeCreateProjectDialog: vi.fn(),
    handleCreateProject: vi.fn(async () => true),
    newProjectRemoteId: "local",
    createProjectRemoteOptions: [{ label: "Local", value: "local" }],
    onChangeNewProjectRemoteId: vi.fn(),
    newProjectSelectedRemote: null,
    newProjectUsesLocalRemote: true,
    newProjectRootPath: "",
    onChangeNewProjectRootPath: vi.fn(),
    handlePickProjectRoot: vi.fn(async () => {}),
    isSettingsOpen: false,
    closeSettingsDialog: vi.fn(),
    settingsTab,
    setSettingsTab: vi.fn(),
    activeStyle: STYLES[0],
    activeTheme: THEMES[0],
    activeThemeKind: "light",
    lightThemeId: "warm-light",
    darkThemeId: "dark",
    themeMode: "light",
    themeSessionOverride: null,
    styleId: STYLES[0].id,
    returnToAuto: vi.fn(),
    setThemeMode: vi.fn(),
    setStyleId: vi.fn(),
    setThemeId: vi.fn(),
    activeMarkdownTheme: MARKDOWN_THEMES[0],
    activeMarkdownStyle: MARKDOWN_STYLES[0],
    markdownThemeId: MARKDOWN_THEMES[0].id,
    markdownStyleId: MARKDOWN_STYLES[0].id,
    diagramThemeOverrideMode: "on",
    diagramLook: DIAGRAM_LOOKS[0].id,
    diagramPalette: DIAGRAM_PALETTES[0].id,
    setMarkdownThemeId: vi.fn(),
    setMarkdownStyleId: vi.fn(),
    setDiagramThemeOverrideMode: vi.fn(),
    setDiagramLook: vi.fn(),
    setDiagramPalette: vi.fn(),
    densityPercent: 100,
    editorFontSizePx: 14,
    fontSizePx: 14,
    setDensityPercent: vi.fn(),
    setEditorFontSizePx: vi.fn(),
    setFontSizePx: vi.fn(),
    remoteConfigs: [],
    onSaveRemotes: vi.fn(),
    telegramConfig: undefined,
    engramHostSettings: {
      developerName: "dev",
      binaryPath: "engram",
      home: "C:\\Users\\greg\\.engram",
    },
    projects: [],
    sessions: [],
    handleOrchestratorStateUpdated: vi.fn(),
    defaultCodexApprovalPolicy: APPROVAL_POLICY_OPTIONS[0].value,
    defaultCodexSandboxMode: SANDBOX_MODE_OPTIONS[0].value,
    setDefaultCodexApprovalPolicy: vi.fn(),
    setDefaultCodexSandboxMode: vi.fn(),
    defaultClaudeApprovalMode: CLAUDE_APPROVAL_OPTIONS[0].value,
    setDefaultClaudeApprovalMode: vi.fn(),
    ...overrides,
  };
}

function getBackdrop(dialogName: string): HTMLElement {
  const dialog = screen.getByRole("dialog", { name: dialogName });
  const backdrop = dialog.parentElement;
  if (!(backdrop instanceof HTMLElement)) {
    throw new Error("Dialog backdrop not found.");
  }
  return backdrop;
}

function renderCreateSessionDialog(overrides: Partial<ComponentProps<typeof AppDialogs>> = {}) {
  const onClose = vi.fn();
  render(
    <AppDialogs
      {...createBaseProps({
        isCreateSessionOpen: true,
        closeCreateSessionDialog: onClose,
        ...overrides,
      })}
    />,
  );
  return onClose;
}

function renderCreateProjectDialog(overrides: Partial<ComponentProps<typeof AppDialogs>> = {}) {
  const onClose = vi.fn();
  render(
    <AppDialogs
      {...createBaseProps({
        isCreateProjectOpen: true,
        closeCreateProjectDialog: onClose,
        ...overrides,
      })}
    />,
  );
  return onClose;
}

afterEach(() => {
  vi.unstubAllGlobals();
});

function renderSettingsDialog(
  settingsTab: PreferencesTabId,
  overrides: Partial<ComponentProps<typeof AppDialogs>> = {},
) {
  const onClose = vi.fn();
  render(
    <AppDialogs
      {...createBaseProps({
        isSettingsOpen: true,
        closeSettingsDialog: onClose,
        settingsTab,
        ...overrides,
      })}
    />,
  );
  return onClose;
}

describe("AppDialogs session model selection", () => {
  it("configures OpenCode approvals from the creation dialog", async () => {
    const change = vi.fn();
    renderCreateSessionDialog({newSessionAgent: "OpenCode", handleDefaultOpenCodeApprovalModeChange: change});
    fireEvent.click(screen.getByRole("combobox", {name: "OpenCode approvals"}));
    fireEvent.click(await screen.findByRole("option", {name: /^Auto-approve/}));
    expect(change).not.toHaveBeenCalled();
    expect(screen.getByRole("combobox", {name: "OpenCode approvals"})).toHaveTextContent("Auto-approve");
  });
  it.each(["Claude", "Codex", "Cursor", "Gemini", "OpenCode"] as const)(
    "keeps %s model selection on the session, not in the create dialog",
    (newSessionAgent) => {
      renderCreateSessionDialog({ newSessionAgent });
      const dialog = within(screen.getByRole("dialog", { name: "New session" }));

      expect(
        dialog.getByText(/model selection lives on the session itself/),
      ).toBeVisible();
      expect(dialog.queryByRole("combobox", { name: /^Model$/ })).toBeNull();
      expect(dialog.getByRole("button", { name: "Create session" })).toBeEnabled();
    },
  );
});

describe("AppDialogs create-dialog backdrop dismissal", () => {
  let originalPlatform: PropertyDescriptor | undefined;
  let originalUserAgentData: PropertyDescriptor | undefined;

  beforeEach(() => {
    originalPlatform = Object.getOwnPropertyDescriptor(navigator, "platform");
    originalUserAgentData = Object.getOwnPropertyDescriptor(
      navigator as NavigatorWithUserAgentData,
      "userAgentData",
    );
    stubPlatform("Win32");
  });

  afterEach(() => {
    if (originalPlatform) {
      Object.defineProperty(navigator, "platform", originalPlatform);
    } else {
      Reflect.deleteProperty(navigator, "platform");
    }
    if (originalUserAgentData) {
      Object.defineProperty(navigator as NavigatorWithUserAgentData, "userAgentData", originalUserAgentData);
    } else {
      Reflect.deleteProperty(navigator as NavigatorWithUserAgentData, "userAgentData");
    }
  });

  function stubPlatform(platform: string) {
    Object.defineProperty(navigator, "platform", {
      configurable: true,
      value: platform,
    });
    Object.defineProperty(navigator as NavigatorWithUserAgentData, "userAgentData", {
      configurable: true,
      value: { platform },
    });
  }

  it("closes the create-session dialog on primary-button backdrop mousedown when idle", () => {
    const onClose = renderCreateSessionDialog();

    fireEvent.mouseDown(getBackdrop("New session"), { button: 0 });

    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("does not close the create-session dialog on non-dismiss backdrop gestures", () => {
    const onClose = renderCreateSessionDialog();

    fireEvent.mouseDown(getBackdrop("New session"), { button: 1 });
    fireEvent.mouseDown(getBackdrop("New session"), { button: 2 });
    stubPlatform("MacIntel");
    fireEvent.mouseDown(getBackdrop("New session"), { button: 0, ctrlKey: true });

    expect(onClose).not.toHaveBeenCalled();
  });

  it("keeps the create-session dialog open while a create request is pending", () => {
    const onClose = renderCreateSessionDialog({ isCreating: true });

    fireEvent.mouseDown(getBackdrop("New session"), { button: 0 });

    expect(onClose).not.toHaveBeenCalled();
  });

  it("closes the create-session dialog with Escape when idle", async () => {
    const onClose = renderCreateSessionDialog();

    fireEvent.keyDown(window, { key: "Escape" });

    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
  });

  it("keeps the create-session dialog open on Escape while creating", async () => {
    const onClose = renderCreateSessionDialog({ isCreating: true });

    fireEvent.keyDown(window, { key: "Escape" });
    await Promise.resolve();

    expect(onClose).not.toHaveBeenCalled();
  });

  it("does not close the create-session dialog when Escape cancels IME composition", async () => {
    const onClose = renderCreateSessionDialog();

    fireEvent.keyDown(window, { key: "Escape", isComposing: true });
    await Promise.resolve();

    expect(onClose).not.toHaveBeenCalled();
  });

  it("closes the Assistant combobox before the create-session dialog", async () => {
    const onClose = renderCreateSessionDialog();
    fireEvent.click(screen.getByRole("combobox", { name: "Assistant" }));
    expect(screen.getByRole("listbox")).toBeInTheDocument();

    fireEvent.keyDown(window, { key: "Escape" });

    await waitFor(() => expect(screen.queryByRole("listbox")).toBeNull());
    expect(onClose).not.toHaveBeenCalled();

    fireEvent.keyDown(window, { key: "Escape" });
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
  });

  it("offers OpenCode as a first-class session agent", () => {
    const onChangeNewSessionAgent = vi.fn();
    renderCreateSessionDialog({ onChangeNewSessionAgent });

    fireEvent.click(screen.getByRole("combobox", { name: "Assistant" }));
    fireEvent.click(screen.getByRole("option", { name: "OpenCode" }));

    expect(onChangeNewSessionAgent).toHaveBeenCalledWith("OpenCode");
  });

  it("closes the create-project dialog on primary-button backdrop mousedown when idle", () => {
    const onClose = renderCreateProjectDialog();

    fireEvent.mouseDown(getBackdrop("Add project"), { button: 0 });

    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("does not close the create-project dialog on non-dismiss backdrop gestures", () => {
    const onClose = renderCreateProjectDialog();

    fireEvent.mouseDown(getBackdrop("Add project"), { button: 1 });
    fireEvent.mouseDown(getBackdrop("Add project"), { button: 2 });
    stubPlatform("MacIntel");
    fireEvent.mouseDown(getBackdrop("Add project"), { button: 0, ctrlKey: true });

    expect(onClose).not.toHaveBeenCalled();
  });

  it("keeps the create-project dialog open while a create request is pending", () => {
    const onClose = renderCreateProjectDialog({ isCreatingProject: true });

    fireEvent.mouseDown(getBackdrop("Add project"), { button: 0 });

    expect(onClose).not.toHaveBeenCalled();
  });

  it("closes the create-project dialog with Escape when idle", async () => {
    const onClose = renderCreateProjectDialog();

    fireEvent.keyDown(window, { key: "Escape" });

    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
  });

  it("keeps the create-project dialog open on Escape while creating", async () => {
    const onClose = renderCreateProjectDialog({ isCreatingProject: true });

    fireEvent.keyDown(window, { key: "Escape" });
    await Promise.resolve();

    expect(onClose).not.toHaveBeenCalled();
  });

  it("closes the Remote combobox before the create-project dialog", async () => {
    const onClose = renderCreateProjectDialog();
    fireEvent.click(screen.getByRole("combobox", { name: "Remote" }));
    expect(screen.getByRole("listbox")).toBeInTheDocument();

    fireEvent.keyDown(window, { key: "Escape" });

    await waitFor(() => expect(screen.queryByRole("listbox")).toBeNull());
    expect(onClose).not.toHaveBeenCalled();

    fireEvent.keyDown(window, { key: "Escape" });
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
  });
});

describe("AppDialogs settings agent defaults", () => {
  it("renders Engram as a visible settings tab with a project selector", async () => {
    renderSettingsDialog("engram", {
      projects: [
        {
          id: "project-1",
          name: "TermAl",
          rootPath: "C:\\github\\Personal\\TermAl",
          remoteId: "local",
          engramDeclared: true,
          engram: {
            enabled: true,
            binaryPath: "engram",
            home: "C:\\Users\\greg\\.engram",
            deadlineMs: 2000,
          },
        },
      ],
    });

    expect(
      screen.getByRole("tab", { name: "Engram", selected: true }),
    ).toBeInTheDocument();
    const projectPicker = screen.getByRole("combobox", { name: "Engram project" });
    expect(projectPicker).toHaveTextContent("TermAl");
    fireEvent.click(projectPicker);
    expect(screen.getByRole("listbox")).toHaveClass("combo-menu");
    expect(screen.getByRole("option", { name: /TermAl/ })).toHaveAttribute("aria-selected", "true");
    fireEvent.click(projectPicker);
    expect(screen.getByLabelText("Engram host binary path")).toHaveValue(
      "engram",
    );
    expect(screen.getByLabelText("Engram host home")).toHaveValue(
      "C:\\Users\\greg\\.engram",
    );
    expect(screen.queryByLabelText("Turn-gated control")).not.toBeInTheDocument();
    await screen.findByText("Policy unknown — Policy unavailable");
  });

  it("closes a settings combobox before the settings dialog", async () => {
    const onClose = renderSettingsDialog("cursor");
    fireEvent.click(
      screen.getByRole("combobox", { name: "Cursor default model" }),
    );
    expect(screen.getByRole("listbox")).toBeInTheDocument();

    fireEvent.keyDown(window, { key: "Escape" });

    await waitFor(() => expect(screen.queryByRole("listbox")).toBeNull());
    expect(onClose).not.toHaveBeenCalled();

    fireEvent.keyDown(window, { key: "Escape" });
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
  });

  it("keeps the settings scroll observers stable across same-tab rerenders", () => {
    const observerInstances: Array<{
      disconnect: ReturnType<typeof vi.fn>;
      observe: ReturnType<typeof vi.fn>;
    }> = [];
    class ResizeObserverMock {
      readonly disconnect = vi.fn();
      readonly observe = vi.fn();

      constructor() {
        observerInstances.push(this);
      }
    }
    vi.stubGlobal("ResizeObserver", ResizeObserverMock);

    const props = createBaseProps({
      isSettingsOpen: true,
      settingsTab: "appearance",
    });
    const { rerender, unmount } = render(<AppDialogs {...props} />);
    const initialObserverCount = observerInstances.length;

    expect(initialObserverCount).toBeGreaterThan(0);
    rerender(
      <AppDialogs
        {...props}
        densityPercent={props.densityPercent + 1}
      />,
    );

    expect(observerInstances).toHaveLength(initialObserverCount);
    expect(
      observerInstances.some((observer) => observer.disconnect.mock.calls.length > 0),
    ).toBe(false);

    rerender(<AppDialogs {...props} settingsTab="themes" />);

    expect(observerInstances.length).toBeGreaterThan(initialObserverCount);
    expect(
      observerInstances.some((observer) => observer.disconnect.mock.calls.length > 0),
    ).toBe(true);

    unmount();

    expect(
      observerInstances.filter((observer) => observer.disconnect.mock.calls.length > 0)
        .length,
    ).toBe(observerInstances.length);
  });

  it("renders the Cursor settings tab", () => {
    renderSettingsDialog("cursor");

    expect(
      screen.getByRole("heading", { name: "Cursor startup settings" }),
    ).toBeInTheDocument();
    expect(screen.getByLabelText("Default model")).toHaveAttribute(
      "id",
      "default-cursor-model",
    );
    expect(screen.getByLabelText("Default Cursor mode")).toBeInTheDocument();
    expect(screen.queryByLabelText("Default Gemini approvals")).toBeNull();
  });

  it("renders the Kimi settings tab with startup defaults", () => {
    renderSettingsDialog("kimi");
    expect(screen.getByRole("heading", { name: "Kimi startup settings" })).toBeInTheDocument();
    expect(screen.getByRole("combobox", { name: "Kimi default model" })).toBeInTheDocument();
    expect(screen.getByRole("combobox", { name: "Default TermAl approvals" })).toHaveTextContent("Ask");
    expect(screen.getByRole("combobox", { name: "Default reasoning effort" })).toHaveTextContent("CLI current");
    expect(screen.getByText("kimi login")).toBeInTheDocument();
  });

  it("renders the Gemini settings tab", () => {
    renderSettingsDialog("gemini");

    expect(
      screen.getByRole("heading", { name: "Gemini startup settings" }),
    ).toBeInTheDocument();
    expect(screen.getByLabelText("Default model")).toHaveAttribute(
      "id",
      "default-gemini-model",
    );
    expect(screen.getByLabelText("Default Gemini approvals")).toBeInTheDocument();
    expect(screen.queryByLabelText("Default Cursor mode")).toBeNull();
  });

  it("renders the OpenCode settings tab", () => {
    renderSettingsDialog("opencode");

    expect(
      screen.getByRole("heading", { name: "OpenCode startup settings" }),
    ).toBeInTheDocument();
    expect(screen.getByLabelText("Default model")).toHaveAttribute(
      "id",
      "default-opencode-model",
    );
    expect(
      screen.getByText(/Auto leaves the agent authoritative\./u),
    ).toBeInTheDocument();
    expect(screen.queryByLabelText("Default Cursor mode")).toBeNull();
    expect(screen.queryByLabelText("Default Gemini approvals")).toBeNull();
  });

  it("renders the Telegram settings tab and fetches initial status", async () => {
    const fetchMock = vi.fn<typeof fetch>(async () => {
      const status = {
        configured: true,
        enabled: true,
        forwardAssistantReplies: false,
        running: false,
        lifecycle: "inProcess",
        linkedChatId: null,
        botTokenMasked: "saved-token",
        subscribedProjectIds: [],
        defaultProjectId: null,
        defaultSessionId: null,
      };
      return new Response(JSON.stringify(status), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });
    vi.stubGlobal("fetch", fetchMock);

    renderSettingsDialog("telegram");

    expect(screen.getByRole("heading", { name: "Telegram" })).toBeInTheDocument();
    expect(screen.getByLabelText("Bot token")).toBeInTheDocument();
    await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));
    expect(fetchMock.mock.calls[0]?.[0]).toBe("/api/telegram/status");
    expect(await screen.findByText("Stopped")).toBeInTheDocument();
    expect(screen.getByLabelText("Bot token")).toHaveAttribute(
      "placeholder",
      "saved-token",
    );
  });

  it("passes app-state Telegram config into the settings tab", async () => {
    const fetchMock = vi.fn<typeof fetch>(async () => {
      const status = {
        configured: false,
        enabled: false,
        forwardAssistantReplies: false,
        running: false,
        lifecycle: "inProcess",
        linkedChatId: null,
        botTokenMasked: null,
        subscribedProjectIds: [],
        defaultProjectId: null,
        defaultSessionId: null,
      };
      return new Response(JSON.stringify(status), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });
    vi.stubGlobal("fetch", fetchMock);

    renderSettingsDialog("telegram", {
      telegramConfig: {
        enabled: true,
        forwardAssistantReplies: true,
        subscribedProjectIds: ["project-1"],
        defaultProjectId: "project-1",
        defaultSessionId: null,
      },
      projects: [
        {
          id: "project-1",
          name: "TermAl",
          rootPath: "/Users/greg/GitHub/Personal/termal",
        },
      ],
    });

    expect(await screen.findByLabelText("Enable relay")).toBeChecked();
    expect(screen.getByLabelText("Forward assistant replies")).toBeChecked();
    expect(
      within(screen.getByLabelText("Telegram subscribed projects")).getByLabelText(
        /TermAl/,
      ),
    ).toBeChecked();
  });

  it("renders the optional Session role input and Clear button in the session popover", () => {
    const setPendingSessionRoleDraft = vi.fn();
    const confirmSessionRename = vi.fn(async () => {});
    const session: Session = {
      id: "session-role-1",
      name: "Coordinator",
      role: "Release Lead",
      emoji: "C",
      agent: "Codex",
      workdir: "C:\\repo",
      model: "gpt-5.4",
      status: "idle",
      preview: "",
      messages: [],
    };
    const { rerender } = render(
      <AppDialogs
        {...createBaseProps({
          pendingSessionRenameSession: session,
          pendingSessionRenameStyle: { left: 100, top: 100 },
          pendingSessionRenameDraft: session.name,
          pendingSessionRoleDraft: session.role ?? "",
          pendingSessionRenameValue: session.name,
          setPendingSessionRoleDraft,
          confirmSessionRename,
        })}
      />,
    );

    const roleInput = screen.getByLabelText("Session role");
    expect(roleInput).toHaveValue("Release Lead");
    fireEvent.change(roleInput, { target: { value: "Reviewer" } });
    expect(setPendingSessionRoleDraft).toHaveBeenCalledWith("Reviewer");

    const clearButton = screen.getByRole("button", { name: "Clear session role" });
    fireEvent.click(clearButton);
    expect(setPendingSessionRoleDraft).toHaveBeenCalledWith("");

    fireEvent.submit(roleInput.closest("form")!);
    expect(confirmSessionRename).toHaveBeenCalledTimes(1);

    rerender(
      <AppDialogs
        {...createBaseProps({
          pendingSessionRenameSession: { ...session, role: null },
          pendingSessionRenameStyle: { left: 100, top: 100 },
          pendingSessionRenameDraft: session.name,
          pendingSessionRoleDraft: "",
          pendingSessionRenameValue: session.name,
          setPendingSessionRoleDraft,
          confirmSessionRename,
        })}
      />,
    );
    expect(screen.queryByRole("button", { name: "Clear session role" })).toBeNull();
  });

  it("renders a Role row in SessionTabStatusTooltip only when role is non-empty", () => {
    const baseSession = {
      agent: "Codex" as const,
      id: "session-tooltip-1",
      model: "gpt-5.4",
      name: "Coordinator",
      status: "idle" as const,
      workdir: "C:\\repo",
    };
    const { rerender } = render(
      <SessionTabStatusTooltip
        codexState={{
          rateLimits: null,
          notices: [],
        }}
        id="tooltip-1"
        projectLookup={new Map()}
        remoteLookup={new Map()}
        session={{ ...baseSession, role: "Team Coordinator" }}
        style={{}}
      />,
    );

    expect(screen.getByText("Role:")).toBeInTheDocument();
    expect(screen.getByText("Team Coordinator")).toBeInTheDocument();

    rerender(
      <SessionTabStatusTooltip
        codexState={{
          rateLimits: null,
          notices: [],
        }}
        id="tooltip-1"
        projectLookup={new Map()}
        remoteLookup={new Map()}
        session={{ ...baseSession, role: null }}
        style={{}}
      />,
    );

    expect(screen.queryByText("Role:")).toBeNull();
  });

  it("sets, edits, and clears Session role via the popover state even when the name is unchanged", async () => {
    const handleRenameSession = vi.fn(
      async (
        _sessionId: string,
        _nextName?: string,
        _nextRole?: string | null,
      ) => true,
    );

    function Harness({
      initialName = "Coordinator",
      initialRole,
    }: {
      initialName?: string;
      initialRole?: string | null;
    }) {
      const [pendingSessionRename, setPendingSessionRename] = useState<{
        sessionId: string;
        clientX: number;
        clientY: number;
      } | null>(null);
      const session = useMemo<Session>(
        () => ({
          id: "session-role-e2e",
          name: initialName,
          role: initialRole ?? null,
          emoji: "C",
          agent: "Codex",
          workdir: "C:\\repo",
          model: "gpt-5.4",
          status: "idle",
          preview: "",
          messages: [],
        }),
        [initialName, initialRole],
      );
      const sessionLookup = useMemo(() => new Map([[session.id, session]]), [session]);
      const dialogState = useAppDialogState({
        selectedProjectId: "__all__",
        activeSession: session,
        workspaceActivePaneId: null,
        projectLookup: new Map(),
        sessionLookup,
        updatingSessionIds: {},
        killingSessionIds: {},
        isCreating: false,
        killRevealSessionId: null,
        setKillRevealSessionId: vi.fn(),
        pendingKillSessionId: null,
        setPendingKillSessionId: vi.fn(),
        pendingSessionRename,
        setPendingSessionRename,
        setIsCreateSessionOpen: vi.fn(),
        setCreateSessionPaneId: vi.fn(),
        setCreateSessionProjectId: vi.fn(),
        setIsCreateProjectOpen: vi.fn(),
        setNewProjectRemoteId: vi.fn(),
        clearRequestError: vi.fn(),
        executeKillSession: vi.fn(async () => {}),
        handleRenameSession,
        handleCloneSessionFromExisting: vi.fn(async () => false),
      });

      return (
        <>
          <button
            type="button"
            onClick={() => dialogState.handleSessionRenameRequest(session.id, 100, 100)}
          >
            Open popover
          </button>
          <AppDialogs
            {...createBaseProps({
              pendingSessionRenameSession: dialogState.pendingSessionRenameSession,
              pendingSessionRenamePopoverRef: dialogState.pendingSessionRenamePopoverRef,
              pendingSessionRenameStyle: dialogState.pendingSessionRenameStyle,
              pendingSessionRenameInputRef: dialogState.pendingSessionRenameInputRef,
              pendingSessionRenameDraft: dialogState.pendingSessionRenameDraft,
              pendingSessionRoleDraft: dialogState.pendingSessionRoleDraft,
              pendingSessionRenameValue: dialogState.pendingSessionRenameValue,
              isPendingSessionRenameCreating: dialogState.isPendingSessionRenameCreating,
              isPendingSessionRenameSubmitting: dialogState.isPendingSessionRenameSubmitting,
              isPendingSessionRenameKilling: dialogState.isPendingSessionRenameKilling,
              schedulePendingSessionRenameClose: dialogState.schedulePendingSessionRenameClose,
              clearPendingSessionRenameCloseTimeout:
                dialogState.clearPendingSessionRenameCloseTimeout,
              closePendingSessionRename: dialogState.closePendingSessionRename,
              confirmSessionRename: dialogState.confirmSessionRename,
              setPendingSessionRenameDraft: dialogState.setPendingSessionRenameDraft,
              setPendingSessionRoleDraft: dialogState.setPendingSessionRoleDraft,
              handlePendingSessionRenameNew: dialogState.handlePendingSessionRenameNew,
              handlePendingSessionRenameKill: dialogState.handlePendingSessionRenameKill,
            })}
          />
        </>
      );
    }

    const { rerender } = render(<Harness initialRole={null} />);

    // 1. Set a role without changing the session name (sends only role).
    fireEvent.click(screen.getByRole("button", { name: "Open popover" }));
    const saveButton1 = await screen.findByRole("button", { name: "Save" });
    fireEvent.change(screen.getByLabelText("Session role"), {
      target: { value: "  Team Coordinator  " },
    });
    fireEvent.click(saveButton1);
    await waitFor(() =>
      expect(handleRenameSession).toHaveBeenLastCalledWith(
        "session-role-e2e",
        undefined,
        "Team Coordinator",
      ),
    );

    // 2. Edit the role without changing the session name (sends only role even
    // if a live update renamed the session while the popover was open).
    rerender(<Harness initialName="Coordinator" initialRole="Team Coordinator" />);
    fireEvent.click(screen.getByRole("button", { name: "Open popover" }));
    const saveButton2 = await screen.findByRole("button", { name: "Save" });
    expect(screen.getByLabelText("Session role")).toHaveValue("Team Coordinator");
    rerender(<Harness initialName="Updated Elsewhere" initialRole="Team Coordinator" />);
    fireEvent.change(screen.getByLabelText("Session role"), {
      target: { value: "Release Reviewer" },
    });
    fireEvent.click(saveButton2);
    await waitFor(() =>
      expect(handleRenameSession).toHaveBeenLastCalledWith(
        "session-role-e2e",
        undefined,
        "Release Reviewer",
      ),
    );

    // 3. Clear the role via the Clear button and Save (sends only role: null).
    rerender(<Harness initialName="Updated Elsewhere" initialRole="Release Reviewer" />);
    fireEvent.click(screen.getByRole("button", { name: "Open popover" }));
    const clearButton = await screen.findByRole("button", {
      name: "Clear session role",
    });
    fireEvent.click(clearButton);
    expect(screen.getByLabelText("Session role")).toHaveValue("");
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() =>
      expect(handleRenameSession).toHaveBeenLastCalledWith(
        "session-role-e2e",
        undefined,
        null,
      ),
    );

    // 4. Rename while a live update sets Role elsewhere must not clear Role.
    rerender(<Harness initialName="Updated Elsewhere" initialRole={null} />);
    fireEvent.click(screen.getByRole("button", { name: "Open popover" }));
    const saveButton4 = await screen.findByRole("button", { name: "Save" });
    rerender(<Harness initialName="Updated Elsewhere" initialRole="Reviewer From Tab B" />);
    fireEvent.change(screen.getByLabelText("Session name"), {
      target: { value: "Renamed In Tab A" },
    });
    fireEvent.click(saveButton4);
    await waitFor(() =>
      expect(handleRenameSession).toHaveBeenLastCalledWith(
        "session-role-e2e",
        "Renamed In Tab A",
        undefined,
      ),
    );
  });
});
