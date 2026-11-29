import {
  useEffect,
  useRef,
  useState,
} from "react";
import {
  SANDBOX_MODE_OPTIONS,
  APPROVAL_POLICY_OPTIONS,
  CLAUDE_APPROVAL_OPTIONS,
  CURSOR_MODE_OPTIONS,
  GEMINI_APPROVAL_OPTIONS,
  OPENCODE_APPROVAL_OPTIONS,
} from "./preferences-panels";
import { ThemedCombobox } from "./preferences/themed-combobox";
import { runnableQueuedPrompts } from "./queued-prompt-runnable";
import {
  claudeEffortComboboxOptions,
  claudeEffortHint,
  codexReasoningEffortComboboxOptions,
  codexReasoningEffortHint,
  currentClaudeEffort,
  currentCodexModelOption,
  currentSessionModelOption,
  manualSessionModelPlaceholder,
  normalizedCodexReasoningEffort,
  normalizedRequestedSessionModel,
  sessionModelCapabilitySummary,
  sessionModelComboboxOptions,
  type ComboboxOption,
} from "./session-model-utils";
import {
  codexFastServiceTier,
  matchingSessionModelOption,
} from "./session-model-options";
import {
  SESSION_MODEL_OPTIONS_DEFERRED_RETRY_LIMIT,
  sessionModelOptionsDeferredRetryDelay,
} from "./session-model-refresh-retry";
import type {
  AgentType,
  ApprovalPolicy,
  ClaudeApprovalMode,
  ClaudeEffortLevel,
  CodexReasoningEffort,
  CursorMode,
  GeminiApprovalMode,
  SandboxMode,
  Session,
  SessionModelOption,
  SessionModelOptionsRefreshRequest,
  SessionSettingsField,
  SessionSettingsValue,
} from "./types";

export function CodexPromptSettingsCard({
  paneId,
  session,
  isUpdating,
  isRefreshingModelOptions,
  isEngramMcpRevocationPending = false,
  modelOptionsError,
  sessionNotice,
  onArchiveThread,
  onCompactThread,
  onForkThread,
  onRequestModelOptions,
  onRollbackThread,
  onSessionSettingsChange,
  onUnarchiveThread,
}: {
  paneId: string;
  session: Session;
  isUpdating: boolean;
  isRefreshingModelOptions: boolean;
  isEngramMcpRevocationPending?: boolean;
  modelOptionsError: string | null;
  sessionNotice: string | null;
  onArchiveThread: (sessionId: string) => void;
  onCompactThread: (sessionId: string) => void;
  onForkThread: (sessionId: string, preferredPaneId: string | null) => void;
  onRequestModelOptions: SessionModelOptionsRefreshRequest;
  onRollbackThread: (sessionId: string, numTurns: number) => void;
  onSessionSettingsChange: (
    sessionId: string,
    field: SessionSettingsField,
    value: SessionSettingsValue,
  ) => void;
  onUnarchiveThread: (sessionId: string) => void;
}) {
  const [rollbackTurnsText, setRollbackTurnsText] = useState("1");

  useSessionModelOptionsAutoRefresh({
    isEngramMcpRevocationPending,
    isRefreshingModelOptions,
    onRequestModelOptions,
    session,
  });

  const modelOptions = sessionModelComboboxOptions(session.modelOptions, session.model);
  const canChangeModel = (session.modelOptions?.length ?? 0) > 0;
  const currentModelOption = currentCodexModelOption(session);
  const reasoningEffortOptions = codexReasoningEffortComboboxOptions(session);
  const currentReasoningEffort = normalizedCodexReasoningEffort(session);
  const modelCapabilityHint = codexReasoningEffortHint(session);
  const fastServiceTier = codexFastServiceTier(session);
  const fastModeOptions: readonly ComboboxOption[] = [
    {
      label: "Standard",
      value: "off",
      description: "Use the standard Codex service tier",
    },
    {
      label: fastServiceTier?.label ?? "Fast",
      value: "on",
      description: fastServiceTier?.description ?? "1.5x speed, increased usage",
    },
  ];
  const hasLiveThread = Boolean(session.externalSessionId);
  // Delivery history rows never run again, so they never block thread actions.
  const hasQueuedPrompts = runnableQueuedPrompts(session).length > 0;
  const threadIsArchived = hasLiveThread && session.codexThreadState === "archived";
  const sessionBusy =
    session.status === "active" ||
    session.status === "approval" ||
    session.status === "stopping";
  const threadActionsDisabled =
    isUpdating ||
    isRefreshingModelOptions ||
    !hasLiveThread ||
    sessionBusy ||
    hasQueuedPrompts;
  const rollbackTurns = Number.parseInt(rollbackTurnsText, 10);
  const hasValidRollbackTurns = Number.isInteger(rollbackTurns) && rollbackTurns > 0;

  useEffect(() => {
    setRollbackTurnsText("1");
  }, [session.id]);

  return (
    <article className="message-card prompt-settings-card">
      <div className="card-label">Session Settings</div>
      <h3>Codex session</h3>
      <div className="prompt-settings-grid">
        <div className="session-control-group">
          <label className="session-control-label" htmlFor={`codex-model-${paneId}`}>
            Codex model
          </label>
          <ThemedCombobox
            id={`codex-model-${paneId}`}
            className="prompt-settings-select"
            value={session.model}
            options={modelOptions}
            disabled={isUpdating || !canChangeModel}
            onChange={(nextValue) => void onSessionSettingsChange(session.id, "model", nextValue)}
          />
          <SessionModelRefreshAction
            disabled={
              isUpdating ||
              isRefreshingModelOptions ||
              sessionBusy ||
              isEngramMcpRevocationPending
            }
            isRefreshing={isRefreshingModelOptions}
            sessionId={session.id}
            onRequestModelOptions={onRequestModelOptions}
          />
          <SessionModelRefreshFeedback
            agent={session.agent}
            isRefreshing={isRefreshingModelOptions}
            modelOptionsError={modelOptionsError}
          />
          <SessionModelDetails option={currentModelOption} />
          <SessionManualModelControl
            paneId={paneId}
            session={session}
            isUpdating={isUpdating}
            onSessionSettingsChange={onSessionSettingsChange}
          />
        </div>
        <div className="session-control-group">
          <label className="session-control-label" htmlFor={`sandbox-mode-${paneId}`}>
            Next prompt sandbox
          </label>
          <ThemedCombobox
            id={`sandbox-mode-${paneId}`}
            className="prompt-settings-select"
            value={session.sandboxMode ?? "workspace-write"}
            options={SANDBOX_MODE_OPTIONS as readonly ComboboxOption[]}
            disabled={isUpdating}
            onChange={(nextValue) =>
              void onSessionSettingsChange(session.id, "sandboxMode", nextValue as SandboxMode)
            }
          />
        </div>
        <div className="session-control-group">
          <label className="session-control-label" htmlFor={`approval-policy-${paneId}`}>
            Next prompt approval
          </label>
          <ThemedCombobox
            id={`approval-policy-${paneId}`}
            className="prompt-settings-select"
            value={session.approvalPolicy ?? "never"}
            options={APPROVAL_POLICY_OPTIONS as readonly ComboboxOption[]}
            disabled={isUpdating}
            onChange={(nextValue) =>
              void onSessionSettingsChange(
                session.id,
                "approvalPolicy",
                nextValue as ApprovalPolicy,
              )
            }
          />
        </div>
        <div className="session-control-group">
          <label className="session-control-label" htmlFor={`reasoning-effort-${paneId}`}>
            Reasoning effort
          </label>
          <ThemedCombobox
            id={`reasoning-effort-${paneId}`}
            className="prompt-settings-select"
            value={currentReasoningEffort}
            options={reasoningEffortOptions}
            disabled={isUpdating}
            onChange={(nextValue) =>
              void onSessionSettingsChange(
                session.id,
                "reasoningEffort",
                nextValue as CodexReasoningEffort,
              )
            }
          />
        </div>
        {fastServiceTier || session.codexFastMode ? (
          <div className="session-control-group">
            <label className="session-control-label" htmlFor={`codex-fast-mode-${paneId}`}>
              Response speed
            </label>
            <ThemedCombobox
              id={`codex-fast-mode-${paneId}`}
              className="prompt-settings-select"
              value={session.codexFastMode ? "on" : "off"}
              options={fastModeOptions}
              disabled={isUpdating}
              onChange={(nextValue) =>
                void onSessionSettingsChange(session.id, "codexFastMode", nextValue)
              }
            />
          </div>
        ) : null}
        <div className="session-control-group session-thread-controls">
          <div className="session-control-label">Thread actions</div>
          <div className="session-action-row">
            <button
              className="session-action-button"
              type="button"
              disabled={threadActionsDisabled}
              onClick={() => void onForkThread(session.id, paneId)}
            >
              Fork thread
            </button>
            <button
              className="session-action-button"
              type="button"
              disabled={threadActionsDisabled}
              onClick={() => void onCompactThread(session.id)}
            >
              Compact
            </button>
          </div>
          <div className="session-action-row">
            <button
              className="session-action-button"
              type="button"
              disabled={threadActionsDisabled || threadIsArchived}
              onClick={() => void onArchiveThread(session.id)}
            >
              Archive
            </button>
            <button
              className="session-action-button"
              type="button"
              disabled={threadActionsDisabled || !threadIsArchived}
              onClick={() => void onUnarchiveThread(session.id)}
            >
              Unarchive
            </button>
          </div>
          <div className="session-action-row session-action-row-rollback">
            <label className="session-control-label" htmlFor={`codex-rollback-turns-${paneId}`}>
              Roll back turns
            </label>
            <input
              id={`codex-rollback-turns-${paneId}`}
              className="themed-input session-action-input"
              type="number"
              min={1}
              step={1}
              value={rollbackTurnsText}
              disabled={isUpdating || isRefreshingModelOptions}
              onChange={(event) => setRollbackTurnsText(event.currentTarget.value)}
            />
            <button
              className="session-action-button"
              type="button"
              disabled={threadActionsDisabled || !hasValidRollbackTurns}
              onClick={() => {
                if (!hasValidRollbackTurns) {
                  return;
                }
                void onRollbackThread(session.id, rollbackTurns);
              }}
            >
              Roll back
            </button>
          </div>
          {!hasLiveThread ? (
            <p className="session-control-status">
              Thread actions unlock after the first Codex prompt creates a live thread for this session.
            </p>
          ) : hasQueuedPrompts ? (
            <p className="session-control-status">
              Wait for queued Codex prompts to finish before changing the live thread.
            </p>
          ) : sessionBusy ? (
            <p className="session-control-status">
              Wait for the current Codex turn or approval to finish before changing the live thread.
            </p>
          ) : threadIsArchived ? (
            <p className="session-control-status">
              This Codex thread is archived. Unarchive it before sending another prompt.
            </p>
          ) : (
            <p className="session-control-hint session-thread-hint">
              Fork creates a new TermAl session attached to a new Codex thread. Archive, unarchive,
              compact, and rollback act on the live Codex thread behind this session.
            </p>
          )}
        </div>
        {sessionNotice ? <p className="session-control-notice">{sessionNotice}</p> : null}
        <p className="session-control-hint">
          {isRefreshingModelOptions
            ? "Loading Codex's live model list for this session. Sandbox, approval, and reasoning changes still apply on the next Codex prompt."
            : canChangeModel
              ? "Model, sandbox, approval, and reasoning changes apply on the next Codex prompt. You can still paste a full Codex model id manually if the live list is behind."
              : "TermAl asks Codex for its live model list when this session opens. New sessions use the configured app default model; set it to default to let Codex choose. You can still paste a full Codex model id manually. Sandbox, approval, and reasoning changes still apply on the next Codex prompt."}
          {modelCapabilityHint ? ` ${modelCapabilityHint}` : ""}
        </p>
      </div>
    </article>
  );
}

export function ClaudePromptSettingsCard({
  paneId,
  session,
  isUpdating,
  isRefreshingModelOptions,
  isEngramMcpRevocationPending = false,
  modelOptionsError,
  onRequestModelOptions,
  onSessionSettingsChange,
}: {
  paneId: string;
  session: Session;
  isUpdating: boolean;
  isRefreshingModelOptions: boolean;
  isEngramMcpRevocationPending?: boolean;
  modelOptionsError: string | null;
  onRequestModelOptions: SessionModelOptionsRefreshRequest;
  onSessionSettingsChange: (
    sessionId: string,
    field: SessionSettingsField,
    value: SessionSettingsValue,
  ) => void;
}) {
  useSessionModelOptionsAutoRefresh({
    isEngramMcpRevocationPending,
    isRefreshingModelOptions,
    onRequestModelOptions,
    session,
  });

  const modelOptions = sessionModelComboboxOptions(session.modelOptions, session.model);
  const sessionBusy =
    session.status === "active" ||
    session.status === "approval" ||
    session.status === "stopping";
  const currentModelOption = currentSessionModelOption(session);
  const currentClaudeEffortValue = currentClaudeEffort(session);
  const claudeEffortOptions = claudeEffortComboboxOptions(session);
  const modelCapabilityHint = claudeEffortHint(session);

  return (
    <article className="message-card prompt-settings-card">
      <div className="card-label">Session Settings</div>
      <h3>Claude session</h3>
      <div className="prompt-settings-grid">
        <div className="session-control-group">
          <label className="session-control-label" htmlFor={`claude-model-${paneId}`}>
            Claude model
          </label>
          <ThemedCombobox
            id={`claude-model-${paneId}`}
            className="prompt-settings-select"
            value={session.model}
            options={modelOptions}
            disabled={isUpdating || isRefreshingModelOptions || !session.modelOptions?.length}
            onChange={(nextValue) => void onSessionSettingsChange(session.id, "model", nextValue)}
          />
          <SessionModelRefreshAction
            disabled={
              isUpdating ||
              isRefreshingModelOptions ||
              sessionBusy ||
              isEngramMcpRevocationPending
            }
            isRefreshing={isRefreshingModelOptions}
            sessionId={session.id}
            onRequestModelOptions={onRequestModelOptions}
          />
          <SessionModelRefreshFeedback
            agent={session.agent}
            isRefreshing={isRefreshingModelOptions}
            modelOptionsError={modelOptionsError}
          />
          <SessionModelDetails option={currentModelOption} />
          <SessionManualModelControl
            paneId={paneId}
            session={session}
            isUpdating={isUpdating}
            onSessionSettingsChange={onSessionSettingsChange}
          />
        </div>
        <div className="session-control-group">
          <label className="session-control-label" htmlFor={`claude-approval-mode-${paneId}`}>
            Claude mode
          </label>
          <ThemedCombobox
            id={`claude-approval-mode-${paneId}`}
            className="prompt-settings-select"
            value={session.claudeApprovalMode ?? "ask"}
            options={CLAUDE_APPROVAL_OPTIONS as readonly ComboboxOption[]}
            disabled={isUpdating}
            onChange={(nextValue) =>
              void onSessionSettingsChange(
                session.id,
                "claudeApprovalMode",
                nextValue as ClaudeApprovalMode,
              )
            }
          />
        </div>
        <div className="session-control-group">
          <label className="session-control-label" htmlFor={`claude-effort-${paneId}`}>
            Claude effort
          </label>
          <ThemedCombobox
            id={`claude-effort-${paneId}`}
            className="prompt-settings-select"
            value={currentClaudeEffortValue}
            options={claudeEffortOptions}
            disabled={isUpdating}
            onChange={(nextValue) =>
              void onSessionSettingsChange(
                session.id,
                "claudeEffort",
                nextValue as ClaudeEffortLevel,
              )
            }
          />
        </div>
        <p className="session-control-hint">
          {isRefreshingModelOptions
            ? "Refreshing Claude's live model list from the session."
            : session.modelOptions?.length
              ? "Claude exposes its live model list during session initialization. Model changes are applied live to the session, and you can still paste a full model id if you need something outside the current list. Ask keeps approval cards, Auto-approve continues through tool requests, Plan keeps Claude in read-only analysis mode, and effort changes restart Claude before the next prompt."
              : "Start the Claude session once to load its live model list. New Claude sessions use the configured app default model; set it to default to let Claude choose. You can still paste a full Claude model id manually."}
          {modelCapabilityHint ? ` ${modelCapabilityHint}` : ""}
        </p>
      </div>
    </article>
  );
}

export function useSessionModelOptionsAutoRefresh({
  isEngramMcpRevocationPending,
  isRefreshingModelOptions,
  onRequestModelOptions,
  session,
}: {
  isEngramMcpRevocationPending: boolean;
  isRefreshingModelOptions: boolean;
  onRequestModelOptions: SessionModelOptionsRefreshRequest;
  session: Session;
}) {
  const requestedSessionIdRef = useRef<string | null>(null);
  const deferredRetryTimerRef = useRef<ReturnType<typeof setTimeout> | null>(
    null,
  );
  const deferredRetryAttemptRef = useRef(0);
  const liveSessionIdRef = useRef<string | null>(session.id);
  const previousSessionBusyRef = useRef(false);
  const previousRevocationPendingRef = useRef(false);
  const lastOutcomeWasDeferredRef = useRef(false);
  const [deferredRetryGeneration, setDeferredRetryGeneration] = useState(0);

  useEffect(() => {
    liveSessionIdRef.current = session.id;
    deferredRetryAttemptRef.current = 0;
    previousSessionBusyRef.current = false;
    previousRevocationPendingRef.current = false;
    lastOutcomeWasDeferredRef.current = false;
    return () => {
      if (liveSessionIdRef.current === session.id) {
        liveSessionIdRef.current = null;
      }
      if (deferredRetryTimerRef.current !== null) {
        clearTimeout(deferredRetryTimerRef.current);
        deferredRetryTimerRef.current = null;
      }
    };
  }, [session.id]);

  useEffect(() => {
    const sessionBusy =
      session.status === "active" ||
      session.status === "approval" ||
      session.status === "stopping";
    const wasBusy = previousSessionBusyRef.current;
    const wasRevocationPending = previousRevocationPendingRef.current;
    previousSessionBusyRef.current = sessionBusy;
    previousRevocationPendingRef.current = isEngramMcpRevocationPending;
    if (sessionBusy || isEngramMcpRevocationPending) {
      if (deferredRetryTimerRef.current !== null) {
        clearTimeout(deferredRetryTimerRef.current);
        deferredRetryTimerRef.current = null;
      }
      // Preserve a completed request latch across ordinary turns. Only a
      // concrete lifecycle 409 rearms automatic refresh; otherwise a broken
      // catalog would restart Claude after every Active -> Idle transition.
      return;
    }
    if (
      lastOutcomeWasDeferredRef.current &&
      ((wasBusy && !sessionBusy) ||
        (wasRevocationPending && !isEngramMcpRevocationPending))
    ) {
      requestedSessionIdRef.current = null;
      deferredRetryAttemptRef.current = 0;
      lastOutcomeWasDeferredRef.current = false;
    }
    if (session.modelOptions?.length) {
      requestedSessionIdRef.current = session.id;
      deferredRetryAttemptRef.current = 0;
      lastOutcomeWasDeferredRef.current = false;
      return;
    }
    if (
      isRefreshingModelOptions ||
      requestedSessionIdRef.current === session.id ||
      deferredRetryAttemptRef.current >=
        SESSION_MODEL_OPTIONS_DEFERRED_RETRY_LIMIT
    ) {
      return;
    }

    const requestSessionId = session.id;
    requestedSessionIdRef.current = requestSessionId;
    void Promise.resolve(onRequestModelOptions(requestSessionId))
      .then((outcome) => {
        if (
          liveSessionIdRef.current !== requestSessionId ||
          requestedSessionIdRef.current !== requestSessionId
        ) {
          return;
        }
        if (outcome !== "deferred") {
          deferredRetryAttemptRef.current = 0;
          lastOutcomeWasDeferredRef.current = false;
          return;
        }
        lastOutcomeWasDeferredRef.current = true;
        if (
          deferredRetryAttemptRef.current >=
          SESSION_MODEL_OPTIONS_DEFERRED_RETRY_LIMIT
        ) {
          return;
        }
        const retryAttempt = deferredRetryAttemptRef.current;
        deferredRetryAttemptRef.current += 1;
        if (deferredRetryTimerRef.current !== null) {
          clearTimeout(deferredRetryTimerRef.current);
        }
        deferredRetryTimerRef.current = setTimeout(() => {
          deferredRetryTimerRef.current = null;
          if (
            liveSessionIdRef.current !== requestSessionId ||
            requestedSessionIdRef.current !== requestSessionId
          ) {
            return;
          }
          requestedSessionIdRef.current = null;
          setDeferredRetryGeneration((current) => current + 1);
        }, sessionModelOptionsDeferredRetryDelay(retryAttempt));
      })
      .catch(() => {
        // The production request reports ordinary failures through its own
        // session error channel. Keep the completed latch and merely prevent
        // an unhandled rejection from custom/test request implementations.
        deferredRetryAttemptRef.current = 0;
        lastOutcomeWasDeferredRef.current = false;
      });
  }, [
    deferredRetryGeneration,
    isEngramMcpRevocationPending,
    isRefreshingModelOptions,
    onRequestModelOptions,
    session.id,
    session.modelOptions,
    session.status,
  ]);
}

export function SessionModelRefreshAction({
  disabled,
  isRefreshing,
  sessionId,
  onRequestModelOptions,
}: {
  disabled: boolean;
  isRefreshing: boolean;
  sessionId: string;
  onRequestModelOptions: SessionModelOptionsRefreshRequest;
}) {
  return (
    <button
      className="ghost-button session-model-refresh-button"
      type="button"
      onClick={() => void onRequestModelOptions(sessionId)}
      disabled={disabled}
    >
      {isRefreshing ? "Refreshing models..." : "Refresh models"}
    </button>
  );
}

export function SessionModelRefreshFeedback({
  agent,
  isRefreshing,
  modelOptionsError,
}: {
  agent: AgentType;
  isRefreshing: boolean;
  modelOptionsError: string | null;
}) {
  if (modelOptionsError) {
    return (
      <p className="session-control-error" role="alert">
        Could not refresh {agent}'s live model list for this session. {modelOptionsError}
      </p>
    );
  }

  if (!isRefreshing) {
    return null;
  }

  return (
    <p className="session-control-status" aria-live="polite">
      Refreshing {agent}'s live model list from the active session.
    </p>
  );
}

function SessionManualModelControl({
  paneId,
  session,
  isUpdating,
  onSessionSettingsChange,
}: {
  paneId: string;
  session: Session;
  isUpdating: boolean;
  onSessionSettingsChange: (
    sessionId: string,
    field: SessionSettingsField,
    value: SessionSettingsValue,
  ) => void;
}) {
  const [customModel, setCustomModel] = useState(session.model);

  useEffect(() => {
    setCustomModel(session.model);
  }, [session.id, session.model]);

  const trimmedCustomModel = customModel.trim();
  const matchedModelOption = matchingSessionModelOption(session.modelOptions, trimmedCustomModel);
  const normalizedCustomModel = normalizedRequestedSessionModel(session, trimmedCustomModel);
  const hasLiveModelList = (session.modelOptions?.length ?? 0) > 0;
  const canApplyCustomModel =
    trimmedCustomModel.length > 0 && normalizedCustomModel !== session.model && !isUpdating;
  const validationMessage =
    trimmedCustomModel.length === 0
      ? null
      : matchedModelOption &&
          normalizedCustomModel === session.model &&
          trimmedCustomModel !== session.model
        ? `${trimmedCustomModel} already resolves to the current session model.`
      : matchedModelOption && normalizedCustomModel !== trimmedCustomModel
        ? `Matches ${matchedModelOption.label} from the current live list. TermAl will apply ${normalizedCustomModel}.`
        : !matchedModelOption && hasLiveModelList
          ? `${trimmedCustomModel} is not in the current live model list. TermAl will still try it on the next prompt.`
          : null;
  const validationTone =
    validationMessage && !matchedModelOption && hasLiveModelList ? "warning" : "info";

  function applyCustomModel() {
    if (!canApplyCustomModel) {
      return;
    }

    void onSessionSettingsChange(session.id, "model", normalizedCustomModel);
  }

  return (
    <div className="session-model-custom">
      <label className="session-control-label" htmlFor={`${session.agent}-custom-model-${paneId}`}>
        Manual model id
      </label>
      <div className="session-model-custom-row">
        <input
          id={`${session.agent}-custom-model-${paneId}`}
          className="themed-input session-model-custom-input"
          type="text"
          value={customModel}
          placeholder={manualSessionModelPlaceholder(session.agent)}
          spellCheck={false}
          autoCapitalize="off"
          autoCorrect="off"
          disabled={isUpdating}
          onChange={(event) => setCustomModel(event.target.value)}
          onKeyDown={(event) => {
            if (event.key !== "Enter") {
              return;
            }

            event.preventDefault();
            applyCustomModel();
          }}
        />
        <button
          type="button"
          className="ghost-button session-model-custom-apply"
          disabled={!canApplyCustomModel}
          onClick={applyCustomModel}
        >
          Apply
        </button>
      </div>
      {validationMessage ? (
        <p
          className={`session-model-custom-validation ${validationTone === "warning" ? "warning" : "info"}`}
          aria-live="polite"
        >
          {validationMessage}
        </p>
      ) : null}
    </div>
  );
}

function SessionModelDetails({
  option,
}: {
  option: SessionModelOption | null;
}) {
  const capabilitySummary = sessionModelCapabilitySummary(option);
  const description = option?.description ?? null;
  const badges = option?.badges ?? [];
  if (!description && badges.length === 0 && !capabilitySummary) {
    return null;
  }

  return (
    <div className="session-model-details" aria-live="polite">
      {description ? (
        <p className="session-model-description">{description}</p>
      ) : null}
      {badges.length > 0 ? (
        <div className="session-model-badges">
          {badges.map((badge) => (
            <span key={badge} className="session-model-badge">
              {badge}
            </span>
          ))}
        </div>
      ) : null}
      {capabilitySummary ? (
        <p className="session-model-description">{capabilitySummary}</p>
      ) : null}
    </div>
  );
}

export function CursorPromptSettingsCard({
  paneId,
  session,
  isUpdating,
  isRefreshingModelOptions,
  isEngramMcpRevocationPending = false,
  modelOptionsError,
  onRequestModelOptions,
  onSessionSettingsChange,
}: {
  paneId: string;
  session: Session;
  isUpdating: boolean;
  isRefreshingModelOptions: boolean;
  isEngramMcpRevocationPending?: boolean;
  modelOptionsError: string | null;
  onRequestModelOptions: SessionModelOptionsRefreshRequest;
  onSessionSettingsChange: (
    sessionId: string,
    field: SessionSettingsField,
    value: SessionSettingsValue,
  ) => void;
}) {
  useSessionModelOptionsAutoRefresh({
    isEngramMcpRevocationPending,
    isRefreshingModelOptions,
    onRequestModelOptions,
    session,
  });

  const modelOptions = sessionModelComboboxOptions(session.modelOptions, session.model);
  const canChangeModel = (session.modelOptions?.length ?? 0) > 0;
  const currentModelOption = currentSessionModelOption(session);
  const sessionBusy =
    session.status === "active" ||
    session.status === "approval" ||
    session.status === "stopping";

  return (
    <article className="message-card prompt-settings-card">
      <div className="card-label">Session Mode</div>
      <h3>Cursor session</h3>
      <div className="prompt-settings-grid">
        <div className="session-control-group">
          <label className="session-control-label" htmlFor={`cursor-model-${paneId}`}>
            Cursor model
          </label>
          <ThemedCombobox
            id={`cursor-model-${paneId}`}
            className="prompt-settings-select"
            value={session.model}
            options={modelOptions}
            disabled={isUpdating || !canChangeModel}
            onChange={(nextValue) =>
              void onSessionSettingsChange(session.id, "model", nextValue)
            }
          />
          <SessionModelRefreshAction
            disabled={
              isUpdating ||
              isRefreshingModelOptions ||
              sessionBusy ||
              isEngramMcpRevocationPending
            }
            isRefreshing={isRefreshingModelOptions}
            sessionId={session.id}
            onRequestModelOptions={onRequestModelOptions}
          />
          <SessionModelRefreshFeedback
            agent={session.agent}
            isRefreshing={isRefreshingModelOptions}
            modelOptionsError={modelOptionsError}
          />
          <SessionModelDetails option={currentModelOption} />
          <SessionManualModelControl
            paneId={paneId}
            session={session}
            isUpdating={isUpdating}
            onSessionSettingsChange={onSessionSettingsChange}
          />
        </div>
        <div className="session-control-group">
          <label className="session-control-label" htmlFor={`cursor-mode-${paneId}`}>
            Cursor mode
          </label>
          <ThemedCombobox
            id={`cursor-mode-${paneId}`}
            className="prompt-settings-select"
            value={session.cursorMode ?? "agent"}
            options={CURSOR_MODE_OPTIONS as readonly ComboboxOption[]}
            disabled={isUpdating}
            onChange={(nextValue) =>
              void onSessionSettingsChange(session.id, "cursorMode", nextValue as CursorMode)
            }
          />
        </div>
        <p className="session-control-hint">
          {isRefreshingModelOptions
            ? "Loading Cursor's live model list for this session."
            : canChangeModel
              ? "Model and mode changes apply to the live Cursor session. You can still paste a full model id manually if Cursor's list is behind."
              : "TermAl asks Cursor for its live model list when this session opens. New sessions use the configured app default model; set it to default to leave Cursor on Auto. You can still paste a full model id manually."}{" "}
          Agent auto-approves tool requests and can edit, Ask keeps approval cards, and Plan
          denies tool requests.
        </p>
      </div>
    </article>
  );
}

export function GeminiPromptSettingsCard({
  paneId,
  session,
  isUpdating,
  isRefreshingModelOptions,
  isEngramMcpRevocationPending = false,
  modelOptionsError,
  onRequestModelOptions,
  onSessionSettingsChange,
}: {
  paneId: string;
  session: Session;
  isUpdating: boolean;
  isRefreshingModelOptions: boolean;
  isEngramMcpRevocationPending?: boolean;
  modelOptionsError: string | null;
  onRequestModelOptions: SessionModelOptionsRefreshRequest;
  onSessionSettingsChange: (
    sessionId: string,
    field: SessionSettingsField,
    value: SessionSettingsValue,
  ) => void;
}) {
  useSessionModelOptionsAutoRefresh({
    isEngramMcpRevocationPending,
    isRefreshingModelOptions,
    onRequestModelOptions,
    session,
  });

  const modelOptions = sessionModelComboboxOptions(session.modelOptions, session.model);
  const canChangeModel = (session.modelOptions?.length ?? 0) > 0;
  const currentModelOption = currentSessionModelOption(session);
  const sessionBusy =
    session.status === "active" ||
    session.status === "approval" ||
    session.status === "stopping";

  const reasoning = session.geminiReasoning;
  const supportsEffortReset = reasoning?.options?.some(
    (option) => option.value === "auto" || option.value === "default",
  );
  const effortOptions = (reasoning?.options ?? []).filter(option =>
    option.value !== "auto" && option.value !== "default",
  );
  const requestedEffort = reasoning?.requested ?? reasoning?.inherited ?? "auto";
  const savedEffortMissing = requestedEffort !== "auto" &&
    !effortOptions.some(option => option.value === requestedEffort);
  const catalogObserved = reasoning?.catalogObserved === true;
  const effortUnavailable = catalogObserved && savedEffortMissing;
  const currentEffort = reasoning?.options?.find(option => option.value === reasoning.current)?.label ?? reasoning?.current;
  const hasEffortChoices = supportsEffortReset || effortOptions.length > 0;

  return (
    <article className="message-card prompt-settings-card">
      <div className="card-label">Session Settings</div>
      <h3>Gemini session</h3>
      <div className="prompt-settings-grid">
        <div className="session-control-group">
          <label className="session-control-label" htmlFor={`gemini-model-${paneId}`}>
            Gemini model
          </label>
          <ThemedCombobox
            id={`gemini-model-${paneId}`}
            className="prompt-settings-select"
            value={currentModelOption?.value ?? session.model}
            options={modelOptions}
            disabled={isUpdating || !canChangeModel}
            onChange={(nextValue) =>
              void onSessionSettingsChange(session.id, "model", nextValue)
            }
          />
          <SessionModelRefreshAction
            disabled={
              isUpdating ||
              isRefreshingModelOptions ||
              sessionBusy ||
              isEngramMcpRevocationPending
            }
            isRefreshing={isRefreshingModelOptions}
            sessionId={session.id}
            onRequestModelOptions={onRequestModelOptions}
          />
          <SessionModelRefreshFeedback
            agent={session.agent}
            isRefreshing={isRefreshingModelOptions}
            modelOptionsError={modelOptionsError}
          />
          <SessionModelDetails option={currentModelOption} />
          <SessionManualModelControl
            paneId={paneId}
            session={session}
            isUpdating={isUpdating}
            onSessionSettingsChange={onSessionSettingsChange}
          />
        </div>
        <div className="session-control-group">
          <label className="session-control-label" htmlFor={`gemini-effort-${paneId}`}>
            Reasoning effort
          </label>
          <ThemedCombobox
            id={`gemini-effort-${paneId}`}
            className="prompt-settings-select"
            value={requestedEffort}
            options={[
              {
                value: "auto",
                label: supportsEffortReset
                  ? "Provider default"
                  : "Keep current provider setting",
              },
              ...effortOptions.map(option => ({ ...option, description: option.description ?? undefined })),
              ...(savedEffortMissing ? [{
                value: requestedEffort,
                label: effortUnavailable ? "Saved effort unavailable" : "Saved effort pending discovery",
                disabled: true,
              }] : []),
            ]}
            disabled={isUpdating || sessionBusy || (!hasEffortChoices && requestedEffort === "auto")}
            onChange={value => void onSessionSettingsChange(session.id, "geminiEffort", value)}
          />
          <p className="session-control-hint">
            {!catalogObserved ? "Reasoning choices have not been discovered for this model."
              : effortUnavailable ? "The saved effort is unavailable for this model."
                : !hasEffortChoices ? "This model or runtime has no selectable reasoning choices."
                  : "Changes apply before the next prompt."}
            {currentEffort ? ` Gemini reports ${currentEffort}.` : ""}
          </p>
        </div>
        <div className="session-control-group">
          <label className="session-control-label" htmlFor={`gemini-approval-mode-${paneId}`}>
            Gemini approval mode
          </label>
          <ThemedCombobox
            id={`gemini-approval-mode-${paneId}`}
            className="prompt-settings-select"
            value={session.geminiApprovalMode ?? "default"}
            options={GEMINI_APPROVAL_OPTIONS as readonly ComboboxOption[]}
            disabled={isUpdating}
            onChange={(nextValue) =>
              void onSessionSettingsChange(
                session.id,
                "geminiApprovalMode",
                nextValue as GeminiApprovalMode,
              )
            }
          />
        </div>
        <p className="session-control-hint">
          {isRefreshingModelOptions
            ? "Loading Gemini's live model list for this session."
            : canChangeModel
              ? "Model changes apply before the next Gemini prompt. You can still paste a full Gemini model id manually if the live list is behind."
              : "TermAl asks Gemini for its live model list when this session opens. New sessions use the configured app default model; set it to default to leave Gemini on Auto. You can still paste a full Gemini model id manually."}{" "}
          Default prompts for approval, Auto edit approves edit tools, YOLO approves all tools,
          and Plan stays read-only. Approval-mode changes apply on the next Gemini prompt.
        </p>
      </div>
    </article>
  );
}

export function OpenCodePromptSettingsCard({
  paneId,
  session,
  isUpdating,
  isRefreshingModelOptions,
  isEngramMcpRevocationPending = false,
  modelOptionsError,
  onRequestModelOptions,
  onSessionSettingsChange,
}: {
  paneId: string;
  session: Session;
  isUpdating: boolean;
  isRefreshingModelOptions: boolean;
  isEngramMcpRevocationPending?: boolean;
  modelOptionsError: string | null;
  onRequestModelOptions: SessionModelOptionsRefreshRequest;
  onSessionSettingsChange: (
    sessionId: string,
    field: SessionSettingsField,
    value: SessionSettingsValue,
  ) => void;
}) {
  useSessionModelOptionsAutoRefresh({
    isEngramMcpRevocationPending,
    isRefreshingModelOptions,
    onRequestModelOptions,
    session,
  });

  const modelOptions: ComboboxOption[] = [
    { label: "Auto", value: "auto", description: "Let OpenCode choose the model" },
    ...sessionModelComboboxOptions(session.modelOptions, session.model).filter(
      (option) => option.value !== "auto",
    ),
  ];
  const modeOptions: ComboboxOption[] = [
    { label: "Auto", value: "auto", description: "Let OpenCode choose the session mode" },
    ...(session.opencodeModeOptions ?? [])
      .filter((option) => option.value !== "auto")
      .map((option) => ({
        label: option.label,
        value: option.value,
        description: option.description ?? undefined,
      })),
  ];
  const effortOptions: ComboboxOption[] = [
    {
      label: "Auto",
      value: "auto",
      description: "Use OpenCode's default variant for the selected model",
    },
    ...(session.opencodeEffortOptions ?? [])
      .filter((option) => option.value !== "auto")
      .map((option) => ({
        label: option.label,
        value: option.value,
        description: option.description ?? undefined,
      })),
  ];
  const sessionBusy =
    session.status === "active" ||
    session.status === "approval" ||
    session.status === "stopping";

  return (
    <article className="message-card prompt-settings-card">
      <div className="card-label">Session Settings</div>
      <h3>OpenCode session</h3>
      <div className="prompt-settings-grid">
        <div className="session-control-group">
          <label className="session-control-label" htmlFor={`opencode-model-${paneId}`}>
            OpenCode model
          </label>
          <ThemedCombobox
            id={`opencode-model-${paneId}`}
            className="prompt-settings-select"
            value={session.opencodeModel ?? "auto"}
            options={modelOptions}
            disabled={isUpdating}
            onChange={(nextValue) =>
              void onSessionSettingsChange(session.id, "model", nextValue)
            }
          />
          <SessionModelRefreshAction
            disabled={
              isUpdating ||
              isRefreshingModelOptions ||
              sessionBusy ||
              isEngramMcpRevocationPending
            }
            isRefreshing={isRefreshingModelOptions}
            sessionId={session.id}
            onRequestModelOptions={onRequestModelOptions}
          />
          <SessionModelRefreshFeedback
            agent={session.agent}
            isRefreshing={isRefreshingModelOptions}
            modelOptionsError={modelOptionsError}
          />
          <p className="session-model-description">
            Effective model: <code>{session.model}</code>
          </p>
        </div>
        <div className="session-control-group">
          <label className="session-control-label" htmlFor={`opencode-effort-${paneId}`}>
            OpenCode reasoning variant
          </label>
          <ThemedCombobox
            id={`opencode-effort-${paneId}`}
            className="prompt-settings-select"
            value={session.opencodeEffort ?? "auto"}
            options={effortOptions}
            disabled={isUpdating}
            onChange={(nextValue) =>
              void onSessionSettingsChange(session.id, "opencodeEffort", nextValue)
            }
          />
          <p className="session-model-description">
            Effective variant: <code>{session.opencodeCurrentEffort ?? "not reported"}</code>
          </p>
        </div>
        <div className="session-control-group">
          <label className="session-control-label" htmlFor={`opencode-mode-${paneId}`}>
            OpenCode mode
          </label>
          <ThemedCombobox
            id={`opencode-mode-${paneId}`}
            className="prompt-settings-select"
            value={session.opencodeMode ?? "auto"}
            options={modeOptions}
            disabled={isUpdating}
            onChange={(nextValue) =>
              void onSessionSettingsChange(session.id, "opencodeMode", nextValue)
            }
          />
          <p className="session-model-description">
            Effective mode: <code>{session.opencodeCurrentMode ?? "not reported"}</code>
          </p>
        </div>
        <div className="session-control-group">
          <label className="session-control-label" htmlFor={`opencode-approval-${paneId}`}>OpenCode approvals</label>
          <ThemedCombobox id={`opencode-approval-${paneId}`}
            value={session.opencodeApprovalMode ?? "ask"}
            options={OPENCODE_APPROVAL_OPTIONS}
            disabled={isUpdating || sessionBusy}
            onChange={(value) => void onSessionSettingsChange(session.id, "opencodeApprovalMode", value)} />
          <p className="session-control-hint">Ask shows ordered permission cards; Auto-approve grants individual tool requests once. Pending manual cards suspend auto-approval. Stop the current turn before changing approvals. Human questions stay interactive. This is not a sandbox.</p>
        </div>
        <p className="session-control-hint">
          Auto follows OpenCode. Reasoning variants are model-specific and come from the live
          OpenCode session. Explicit TermAl choices are re-applied after session new, resume, or
          load before the next prompt.
        </p>
      </div>
    </article>
  );
}
