import type { OpenCodeApprovalMode } from "./types";
import {
  useEffect,
  useMemo,
  useState,
} from "react";
import {
  areRemoteConfigsEqual,
  CLAUDE_EFFORT_OPTIONS,
  CODEX_REASONING_EFFORT_OPTIONS,
  remoteBadgeLabel,
  type ComboboxOption,
} from "./session-model-utils";
import {
  DENSITY_STEP_PERCENT,
  DEFAULT_DENSITY_PERCENT,
  DEFAULT_EDITOR_FONT_SIZE_PX,
  DEFAULT_FONT_SIZE_PX,
  DIAGRAM_LOOKS,
  DIAGRAM_PALETTES,
  MARKDOWN_STYLES,
  MARKDOWN_THEMES,
  MAX_DENSITY_PERCENT,
  MAX_EDITOR_FONT_SIZE_PX,
  MAX_FONT_SIZE_PX,
  MIN_DENSITY_PERCENT,
  MIN_EDITOR_FONT_SIZE_PX,
  MIN_FONT_SIZE_PX,
  STYLES,
  THEMES,
  getThemeKind,
  type DiagramLook,
  type DiagramPalette,
  type DiagramThemeOverrideMode,
  type MarkdownStyleId,
  type MarkdownThemeId,
  type StyleId,
  type ThemeId,
  type ThemeKind,
  type ThemeMode,
} from "./themes";
import { primaryModifierLabel } from "./app-utils";
import {
  isLocalRemoteId,
  remoteConnectionLabel,
} from "./remotes";
import type {
  AgentType,
  ApprovalPolicy,
  ClaudeApprovalMode,
  ClaudeEffortLevel,
  CodexReasoningEffort,
  CursorMode,
  GeminiApprovalMode,
  Project,
  RemoteConfig,
  SandboxMode,
  Session,
  SessionModelOption,
} from "./types";
import {
  AgentDefaultModelControl,
  defaultModelOptionsFromSessions,
} from "./preferences/agent-default-model-control";
import { ThemedCombobox } from "./preferences/themed-combobox";
import {
  remoteLifecycleKey,
  useRemoteLifecycleActions,
} from "./preferences/use-remote-lifecycle-actions";

export const SANDBOX_MODE_OPTIONS = [
  { label: "workspace-write", value: "workspace-write" },
  { label: "read-only", value: "read-only" },
  { label: "danger-full-access", value: "danger-full-access" },
] as const;
export const APPROVAL_POLICY_OPTIONS = [
  { label: "never", value: "never" },
  { label: "auto-approve", value: "auto-approve" },
  { label: "on-request", value: "on-request" },
  { label: "untrusted", value: "untrusted" },
  { label: "on-failure", value: "on-failure" },
] as const;
export const CLAUDE_APPROVAL_OPTIONS = [
  { label: "ask", value: "ask" },
  { label: "auto-approve", value: "auto-approve" },
  { label: "plan", value: "plan" },
] as const satisfies readonly {
  label: string;
  value: Exclude<ClaudeApprovalMode, "read-only-auto-approve">;
}[];
export const ALL_CLAUDE_APPROVAL_MODES = [
  "ask",
  "auto-approve",
  "plan",
  "read-only-auto-approve",
] as const satisfies readonly ClaudeApprovalMode[];
export const INTERNAL_CLAUDE_APPROVAL_MODES = new Set<ClaudeApprovalMode>([
  "read-only-auto-approve",
]);
export const CURSOR_MODE_OPTIONS = [
  {
    label: "agent",
    value: "agent",
    description: "Allow edits and auto-approve tool requests",
  },
  {
    label: "plan",
    value: "plan",
    description: "Stay read-only and deny tool requests",
  },
  {
    label: "ask",
    value: "ask",
    description: "Keep approval cards before tool use",
  },
] as const;
export const GEMINI_APPROVAL_OPTIONS = [
  { label: "default", value: "default" },
  { label: "auto_edit", value: "auto_edit" },
  { label: "yolo", value: "yolo" },
  { label: "plan", value: "plan" },
] as const;

export function ThemePreferencesPanel({
  activeStyle,
  activeTheme,
  activeThemeKind,
  darkThemeId,
  lightThemeId,
  styleId,
  themeMode,
  themeSessionOverride,
  onReturnToAuto,
  onSelectMode,
  onSelectStyle,
  onSelectTheme,
}: {
  activeStyle: (typeof STYLES)[number];
  activeTheme: (typeof THEMES)[number];
  activeThemeKind: ThemeKind;
  darkThemeId: ThemeId;
  lightThemeId: ThemeId;
  styleId: StyleId;
  themeMode: ThemeMode;
  themeSessionOverride: ThemeKind | null;
  onReturnToAuto: () => void;
  onSelectMode: (mode: ThemeMode) => void;
  onSelectStyle: (styleId: StyleId) => void;
  onSelectTheme: (themeId: ThemeId) => void;
}) {
  return (
    <section className="settings-panel-stack theme-preferences-layout">
      <StylePicker
        activeStyle={activeStyle}
        styleId={styleId}
        onSelectStyle={onSelectStyle}
        compact
      />
      <ThemePicker
        activeTheme={activeTheme}
        activeThemeKind={activeThemeKind}
        darkThemeId={darkThemeId}
        lightThemeId={lightThemeId}
        themeMode={themeMode}
        themeSessionOverride={themeSessionOverride}
        onReturnToAuto={onReturnToAuto}
        onSelectMode={onSelectMode}
        onSelectTheme={onSelectTheme}
      />
    </section>
  );
}

export function ThemeSwatchPreview({
  className = "",
  theme,
}: {
  className?: string;
  theme: (typeof THEMES)[number];
}) {
  const accentSwatches = theme.swatches.slice(1);
  const previewBars = [
    accentSwatches[0],
    accentSwatches[1] ?? accentSwatches[0],
    accentSwatches[0],
  ];

  return (
    <span
      className={`theme-swatch-preview ${className}`.trim()}
      aria-hidden="true"
      style={{ background: theme.swatches[0] }}
    >
      <span className="theme-swatch-preview-chrome">
        <span style={{ background: previewBars[0] }} />
        <span style={{ background: previewBars[1] }} />
      </span>
      <span className="theme-swatch-preview-content">
        {previewBars.map((swatch, index) => (
          <span
            key={`${theme.id}-preview-${index}`}
            className={`theme-swatch-preview-bar theme-swatch-preview-bar-${index + 1}`}
            style={{ background: swatch }}
          />
        ))}
      </span>
    </span>
  );
}

export function ThemePicker({
  activeTheme,
  activeThemeKind,
  darkThemeId,
  lightThemeId,
  themeMode,
  themeSessionOverride,
  onReturnToAuto,
  onSelectMode,
  onSelectTheme,
}: {
  activeTheme: (typeof THEMES)[number];
  activeThemeKind: ThemeKind;
  darkThemeId: ThemeId;
  lightThemeId: ThemeId;
  themeMode: ThemeMode;
  themeSessionOverride: ThemeKind | null;
  onReturnToAuto: () => void;
  onSelectMode: (mode: ThemeMode) => void;
  onSelectTheme: (themeId: ThemeId) => void;
}) {
  const catalogKind = themeMode === "auto" ? null : themeMode;
  const catalogTitle =
    themeMode === "light"
      ? "Light themes"
      : themeMode === "dark"
        ? "Dark themes"
        : "All themes";
  const visibleThemes = THEMES.filter(
    (theme) => catalogKind === null || getThemeKind(theme.id) === catalogKind,
  );
  const lightTheme =
    THEMES.find((theme) => theme.id === lightThemeId) ?? activeTheme;
  const darkTheme =
    THEMES.find((theme) => theme.id === darkThemeId) ?? activeTheme;
  const shortcutLabel = `${primaryModifierLabel() === "Cmd" ? "⌘" : "Ctrl"} ⇧ L`;

  return (
    <section className="theme-panel theme-pairing-panel">
      <section className="theme-settings-section theme-mode-section">
        <div className="theme-section-heading">
          <div>
            <h3>Mode</h3>
            <p>Choose a fixed appearance or follow your system.</p>
          </div>
          <kbd className="theme-shortcut-label">{shortcutLabel}</kbd>
        </div>

        <div
          className="theme-mode-segmented"
          role="group"
          aria-label="Theme mode"
        >
          {(["light", "dark", "auto"] as const).map((mode) => (
            <button
              key={mode}
              className={`theme-mode-segment ${themeMode === mode ? "selected" : ""}`}
              type="button"
              aria-pressed={themeMode === mode}
              onClick={() => onSelectMode(mode)}
            >
              {mode !== "auto" ? (
                <span className="theme-mode-segment-icon" aria-hidden="true">
                  {mode === "light" ? "☀︎" : "☾"}
                </span>
              ) : null}
              {mode === "light" ? "Light" : mode === "dark" ? "Dark" : "Auto"}
            </button>
          ))}
        </div>

        {themeMode === "auto" && themeSessionOverride ? (
          <div className="theme-auto-override-notice" role="status">
            <span>
              Auto is overridden with {themeSessionOverride} for this session.
            </span>
            <button className="ghost-button" type="button" onClick={onReturnToAuto}>
              Return to Auto
            </button>
          </div>
        ) : null}
      </section>

      <section className="theme-settings-section theme-pair-section">
        <div className="theme-section-heading">
          <div>
            <h3>Your pair</h3>
            <p>TermAl switches between these two themes.</p>
          </div>
        </div>
        <div className="theme-pair-grid" role="group" aria-label="Theme pair">
          {([
            ["light", lightTheme],
            ["dark", darkTheme],
          ] as const).map(([kind, theme]) => {
            const isActive = activeThemeKind === kind && activeTheme.id === theme.id;

            return (
              <article
                key={kind}
                className={`theme-pair-card ${isActive ? "active" : ""}`}
                aria-label={`${kind === "light" ? "Light" : "Dark"} theme: ${theme.name}`}
              >
                <div className="theme-pair-card-topline">
                  <span className="theme-pair-kind">
                    <span aria-hidden="true">{kind === "light" ? "☀︎" : "☾"}</span>
                    {kind === "light" ? "Light theme" : "Dark theme"}
                  </span>
                  {isActive ? <span className="theme-pair-active-badge">Active</span> : null}
                </div>
                <ThemeSwatchPreview className="theme-pair-preview" theme={theme} />
                <div className="theme-pair-copy">
                  <strong>{theme.name}</strong>
                  <span>{theme.description}</span>
                </div>
              </article>
            );
          })}
        </div>
      </section>

      <section className="theme-settings-section theme-catalog-section">
        <div className="theme-catalog-heading">
          <div className="theme-section-heading">
            <div>
              <h3>{catalogTitle}</h3>
              <p>
                {themeMode === "auto"
                  ? "Choose either theme; your system decides which one is active."
                  : `Choose the ${themeMode} theme used by this mode.`}
              </p>
            </div>
          </div>
        </div>

        <div className="theme-option-list-shell">
          <div
            className="theme-option-list theme-catalog-grid"
            role="group"
            aria-label="UI themes"
          >
            {visibleThemes.map((theme) => {
              const themeKind = getThemeKind(theme.id);
              const isSelected =
                theme.id ===
                (themeKind === "dark" ? darkThemeId : lightThemeId);

              return (
                <button
                  key={theme.id}
                  className={`theme-option theme-catalog-card ${isSelected ? "selected" : ""}`}
                  type="button"
                  aria-pressed={isSelected}
                  aria-label={`${theme.name}, ${themeKind} theme${isSelected ? `, selected for ${themeKind} slot` : ""}`}
                  title={theme.description}
                  onClick={() => onSelectTheme(theme.id)}
                >
                  <ThemeSwatchPreview theme={theme} />
                  <span className="theme-catalog-card-footer">
                    <strong className="theme-option-title">{theme.name}</strong>
                    {isSelected ? <span aria-hidden="true">✓</span> : null}
                  </span>
                </button>
              );
            })}
          </div>
        </div>
      </section>
    </section>
  );
}

export function StyleTreatmentPreview({ styleId }: { styleId: StyleId }) {
  return (
    <span
      className={`theme-option-preview style-treatment-preview style-treatment-preview-${styleId}`.trim()}
      aria-hidden="true"
    >
      <span className="style-treatment-preview-frame">
        <span className="style-treatment-preview-header">
          <span className="style-treatment-preview-dot" />
          <span className="style-treatment-preview-line" />
        </span>
        <span className="style-treatment-preview-block style-treatment-preview-block-primary" />
        <span className="style-treatment-preview-block style-treatment-preview-block-secondary" />
      </span>
    </span>
  );
}

export function StylePicker({
  activeStyle,
  compact = false,
  styleId,
  onSelectStyle,
}: {
  activeStyle: (typeof STYLES)[number];
  compact?: boolean;
  styleId: StyleId;
  onSelectStyle: (styleId: StyleId) => void;
}) {
  return (
    <section className={`theme-panel style-panel ${compact ? "style-panel-compact" : ""}`.trim()}>
      <div className="theme-panel-header">
        <div>
          <p className="session-control-label">Style</p>
          <p className="theme-panel-copy">{activeStyle.description}</p>
        </div>
      </div>

      <div className="theme-option-list-shell">
        <div
          className={`theme-option-list style-option-list ${compact ? "style-option-list-compact" : ""}`.trim()}
          role="radiogroup"
          aria-label="UI style"
        >
          {STYLES.map((style) => {
            const isSelected = style.id === styleId;

            return (
              <button
                key={style.id}
                className={`theme-option ${isSelected ? "selected" : ""}`}
                type="button"
                role="radio"
                aria-checked={isSelected}
                title={style.description}
                onClick={() => onSelectStyle(style.id)}
              >
                <StyleTreatmentPreview styleId={style.id} />
                <span className="theme-option-main">
                  <span className="theme-option-title-row">
                    <strong className="theme-option-title">{style.name}</strong>
                  </span>
                </span>
              </button>
            );
          })}
        </div>
      </div>
    </section>
  );
}

export function MarkdownPreferencesPanel({
  activeMarkdownTheme,
  activeMarkdownStyle,
  markdownThemeId,
  markdownStyleId,
  diagramThemeOverrideMode,
  diagramLook,
  diagramPalette,
  onSelectMarkdownTheme,
  onSelectMarkdownStyle,
  onSelectDiagramThemeOverrideMode,
  onSelectDiagramLook,
  onSelectDiagramPalette,
}: {
  activeMarkdownTheme: (typeof MARKDOWN_THEMES)[number];
  activeMarkdownStyle: (typeof MARKDOWN_STYLES)[number];
  markdownThemeId: MarkdownThemeId;
  markdownStyleId: MarkdownStyleId;
  diagramThemeOverrideMode: DiagramThemeOverrideMode;
  diagramLook: DiagramLook;
  diagramPalette: DiagramPalette;
  onSelectMarkdownTheme: (id: MarkdownThemeId) => void;
  onSelectMarkdownStyle: (id: MarkdownStyleId) => void;
  onSelectDiagramThemeOverrideMode: (mode: DiagramThemeOverrideMode) => void;
  onSelectDiagramLook: (look: DiagramLook) => void;
  onSelectDiagramPalette: (palette: DiagramPalette) => void;
}) {
  const activeDiagramLook =
    DIAGRAM_LOOKS.find((option) => option.id === diagramLook) ??
    DIAGRAM_LOOKS[0];
  const activeDiagramPalette =
    DIAGRAM_PALETTES.find((option) => option.id === diagramPalette) ??
    DIAGRAM_PALETTES[0];
  const diagramOverrideOptions: ReadonlyArray<{
    id: DiagramThemeOverrideMode;
    name: string;
    description: string;
  }> = [
    {
      id: "on",
      name: "Override",
      description:
        "Strip author themes from Mermaid diagrams so the Markdown theme always wins. Coherent across a mixed document.",
    },
    {
      id: "off",
      name: "Respect",
      description:
        "Honor diagram-author `%%{init: ...}%%` directives. Useful when preserving original styling matters.",
    },
  ];
  return (
    <section className="settings-panel-stack theme-preferences-layout">
      <section className="theme-panel style-panel style-panel-compact">
        <div className="theme-panel-header">
          <div>
            <p className="session-control-label">Markdown style</p>
            <p className="theme-panel-copy">{activeMarkdownStyle.description}</p>
          </div>
        </div>

        <div className="theme-option-list-shell">
          <div
            className="theme-option-list style-option-list style-option-list-compact"
            role="radiogroup"
            aria-label="Markdown style"
          >
            {MARKDOWN_STYLES.map((style) => {
              const isSelected = style.id === markdownStyleId;
              return (
                <button
                  key={style.id}
                  className={`theme-option ${isSelected ? "selected" : ""}`}
                  type="button"
                  role="radio"
                  aria-checked={isSelected}
                  title={style.description}
                  onClick={() => onSelectMarkdownStyle(style.id)}
                >
                  <span className="theme-option-main">
                    <span className="theme-option-title-row">
                      <strong className="theme-option-title">{style.name}</strong>
                    </span>
                  </span>
                </button>
              );
            })}
          </div>
        </div>
      </section>

      <section className="theme-panel">
        <div className="theme-panel-header">
          <div>
            <p className="session-control-label">Markdown theme</p>
            <p className="theme-panel-copy">{activeMarkdownTheme.description}</p>
          </div>
        </div>

        <div className="theme-option-list-shell">
          <div
            className="theme-option-list"
            role="radiogroup"
            aria-label="Markdown theme"
          >
            {MARKDOWN_THEMES.map((theme) => {
              const isSelected = theme.id === markdownThemeId;
              return (
                <button
                  key={theme.id}
                  className={`theme-option ${isSelected ? "selected" : ""}`}
                  type="button"
                  role="radio"
                  aria-checked={isSelected}
                  onClick={() => onSelectMarkdownTheme(theme.id)}
                >
                  <span className="theme-option-main">
                    <span className="theme-option-title-row">
                      <strong className="theme-option-title">{theme.name}</strong>
                    </span>
                    <span className="theme-option-copy">{theme.description}</span>
                  </span>
                  <span className="theme-option-preview" aria-hidden="true">
                    {theme.swatches.map((swatch, swatchIndex) => (
                      <span
                        key={`${theme.id}-${swatchIndex}-${swatch}`}
                        className="theme-option-swatch"
                        style={
                          swatch === "inherit"
                            ? { background: "transparent", border: "1px dashed currentColor" }
                            : { background: swatch }
                        }
                      />
                    ))}
                  </span>
                </button>
              );
            })}
          </div>
        </div>
      </section>

      <section className="theme-panel style-panel style-panel-compact">
        <div className="theme-panel-header">
          <div>
            <p className="session-control-label">Diagram theme override</p>
            <p className="theme-panel-copy">
              {
                (
                  diagramOverrideOptions.find(
                    (option) => option.id === diagramThemeOverrideMode,
                  ) ?? diagramOverrideOptions[0]
                ).description
              }
            </p>
          </div>
        </div>

        <div className="theme-option-list-shell">
          <div
            className="theme-option-list style-option-list style-option-list-compact"
            role="radiogroup"
            aria-label="Diagram theme override"
          >
            {diagramOverrideOptions.map((option) => {
              const isSelected = option.id === diagramThemeOverrideMode;
              return (
                <button
                  key={option.id}
                  className={`theme-option ${isSelected ? "selected" : ""}`}
                  type="button"
                  role="radio"
                  aria-checked={isSelected}
                  title={option.description}
                  onClick={() => onSelectDiagramThemeOverrideMode(option.id)}
                >
                  <span className="theme-option-main">
                    <span className="theme-option-title-row">
                      <strong className="theme-option-title">{option.name}</strong>
                    </span>
                  </span>
                </button>
              );
            })}
          </div>
        </div>
      </section>

      <section className="theme-panel style-panel style-panel-compact">
        <div className="theme-panel-header">
          <div>
            <p className="session-control-label">Diagram look</p>
            <p className="theme-panel-copy">{activeDiagramLook.description}</p>
          </div>
        </div>

        <div className="theme-option-list-shell">
          <div
            className="theme-option-list style-option-list style-option-list-compact"
            role="radiogroup"
            aria-label="Diagram look"
          >
            {DIAGRAM_LOOKS.map((option) => {
              const isSelected = option.id === diagramLook;
              return (
                <button
                  key={option.id}
                  className={`theme-option ${isSelected ? "selected" : ""}`}
                  type="button"
                  role="radio"
                  aria-checked={isSelected}
                  title={option.description}
                  onClick={() => onSelectDiagramLook(option.id)}
                >
                  <span className="theme-option-main">
                    <span className="theme-option-title-row">
                      <strong className="theme-option-title">{option.name}</strong>
                    </span>
                  </span>
                </button>
              );
            })}
          </div>
        </div>
      </section>

      <section className="theme-panel style-panel style-panel-compact">
        <div className="theme-panel-header">
          <div>
            <p className="session-control-label">Diagram palette</p>
            <p className="theme-panel-copy">{activeDiagramPalette.description}</p>
          </div>
        </div>

        <div className="theme-option-list-shell">
          <div
            className="theme-option-list style-option-list style-option-list-compact"
            role="radiogroup"
            aria-label="Diagram palette"
          >
            {DIAGRAM_PALETTES.map((option) => {
              const isSelected = option.id === diagramPalette;
              return (
                <button
                  key={option.id}
                  className={`theme-option ${isSelected ? "selected" : ""}`}
                  type="button"
                  role="radio"
                  aria-checked={isSelected}
                  title={option.description}
                  onClick={() => onSelectDiagramPalette(option.id)}
                >
                  <span className="theme-option-main">
                    <span className="theme-option-title-row">
                      <strong className="theme-option-title">{option.name}</strong>
                    </span>
                  </span>
                </button>
              );
            })}
          </div>
        </div>
      </section>
    </section>
  );
}

export function AppearancePreferencesPanel({
  densityPercent,
  editorFontSizePx,
  fontSizePx,
  onSelectDensity,
  onSelectEditorFontSize,
  onSelectFontSize,
}: {
  densityPercent: number;
  editorFontSizePx: number;
  fontSizePx: number;
  onSelectDensity: (densityPercent: number) => void;
  onSelectEditorFontSize: (fontSizePx: number) => void;
  onSelectFontSize: (fontSizePx: number) => void;
}) {
  const canDecreaseFontSize = fontSizePx > MIN_FONT_SIZE_PX;
  const canIncreaseFontSize = fontSizePx < MAX_FONT_SIZE_PX;
  const canDecreaseEditorFontSize = editorFontSizePx > MIN_EDITOR_FONT_SIZE_PX;
  const canIncreaseEditorFontSize = editorFontSizePx < MAX_EDITOR_FONT_SIZE_PX;

  return (
    <section className="settings-panel-stack">
      <article className="message-card prompt-settings-card appearance-settings-card">
        <div className="card-label">Appearance</div>
        <h3>Font sizes</h3>
        <div className="prompt-settings-grid appearance-settings-grid">
          <FontSizePreferenceControl
            canDecrease={canDecreaseFontSize}
            canIncrease={canIncreaseFontSize}
            controlsLabel="UI font size controls"
            defaultValue={DEFAULT_FONT_SIZE_PX}
            decreaseId="font-size-decrease"
            label="UI"
            onSelectFontSize={onSelectFontSize}
            resetId="font-size-reset"
            value={fontSizePx}
          />
          <FontSizePreferenceControl
            canDecrease={canDecreaseEditorFontSize}
            canIncrease={canIncreaseEditorFontSize}
            controlsLabel="Editor font size controls"
            defaultValue={DEFAULT_EDITOR_FONT_SIZE_PX}
            decreaseId="editor-font-size-decrease"
            label="Editor"
            onSelectFontSize={onSelectEditorFontSize}
            resetId="editor-font-size-reset"
            value={editorFontSizePx}
          />
          <p className="session-control-hint">
            UI changes apply across the interface. Editor changes affect source and diff editors. Both are saved in this browser.
          </p>
        </div>
      </article>

      <article className="message-card prompt-settings-card appearance-settings-card density-settings-card">
        <div className="card-label">Layout</div>
        <h3>Density</h3>
        <DensityPreferenceControl densityPercent={densityPercent} onSelectDensity={onSelectDensity} />
      </article>
    </section>
  );
}

export function FontSizePreferenceControl({
  canDecrease,
  canIncrease,
  controlsLabel,
  defaultValue,
  decreaseId,
  label,
  onSelectFontSize,
  resetId,
  value,
}: {
  canDecrease: boolean;
  canIncrease: boolean;
  controlsLabel: string;
  defaultValue: number;
  decreaseId: string;
  label: string;
  onSelectFontSize: (fontSizePx: number) => void;
  resetId: string;
  value: number;
}) {
  return (
    <>
      <div className="session-control-group">
        <label className="session-control-label" htmlFor={decreaseId}>
          {label}
        </label>
        <div className="font-size-controls" role="group" aria-label={controlsLabel}>
          <button
            id={decreaseId}
            className="ghost-button font-size-stepper"
            type="button"
            onClick={() => onSelectFontSize(value - 1)}
            disabled={!canDecrease}
          >
            A-
          </button>
          <div className="font-size-readout" aria-live="polite">
            <strong className="font-size-readout-value">{value}px</strong>
            <span className="font-size-readout-copy">
              {value === defaultValue ? "Default" : "Live"}
            </span>
          </div>
          <button
            className="ghost-button font-size-stepper"
            type="button"
            onClick={() => onSelectFontSize(value + 1)}
            disabled={!canIncrease}
          >
            A+
          </button>
        </div>
      </div>
      <div className="session-control-group">
        <label className="session-control-label" htmlFor={resetId}>
          Reset
        </label>
        <button
          id={resetId}
          className="ghost-button font-size-reset"
          type="button"
          onClick={() => onSelectFontSize(defaultValue)}
          disabled={value === defaultValue}
        >
          Use default
        </button>
      </div>
    </>
  );
}

export function DensityPreferenceControl({
  densityPercent,
  onSelectDensity,
}: {
  densityPercent: number;
  onSelectDensity: (densityPercent: number) => void;
}) {
  const densityDescription = describeDensityPreference(densityPercent);

  return (
    <div className="prompt-settings-grid appearance-settings-grid density-settings-grid">
      <div className="session-control-group density-range-group">
        <label className="session-control-label" htmlFor="density-scale-slider">
          UI density
        </label>
        <div className="density-slider-shell">
          <input
            id="density-scale-slider"
            className="density-slider"
            type="range"
            min={MIN_DENSITY_PERCENT}
            max={MAX_DENSITY_PERCENT}
            step={DENSITY_STEP_PERCENT}
            value={densityPercent}
            aria-valuetext={`${densityPercent}% ${densityDescription}`}
            onChange={(event) => onSelectDensity(Number.parseInt(event.target.value, 10))}
          />
          <div className="density-slider-labels" aria-hidden="true">
            <span>Compact</span>
            <span>Default</span>
            <span>Comfortable</span>
          </div>
        </div>
      </div>
      <div className="session-control-group">
        <p className="session-control-label">Current</p>
        <div className="font-size-readout density-readout" aria-live="polite">
          <strong className="font-size-readout-value">{densityPercent}%</strong>
          <span className="font-size-readout-copy">{densityDescription}</span>
        </div>
      </div>
      <div className="session-control-group">
        <label className="session-control-label" htmlFor="density-reset">
          Reset
        </label>
        <button
          id="density-reset"
          className="ghost-button font-size-reset"
          type="button"
          onClick={() => onSelectDensity(DEFAULT_DENSITY_PERCENT)}
          disabled={densityPercent === DEFAULT_DENSITY_PERCENT}
        >
          Use default
        </button>
      </div>
      <p className="session-control-hint">
        Density scales spacing, control sizes, and pane widths without changing your font settings. It is saved in this browser.
      </p>
    </div>
  );
}

export function describeDensityPreference(densityPercent: number) {
  if (densityPercent < DEFAULT_DENSITY_PERCENT) {
    return densityPercent <= 85 ? "Compact" : "Tight";
  }

  if (densityPercent > DEFAULT_DENSITY_PERCENT) {
    return densityPercent >= 115 ? "Airy" : "Comfortable";
  }

  return "Default";
}

export function validateRemoteDrafts(remotes: RemoteConfig[]): string | null {
  let hasLocalRemote = false;
  const seenIds = new Set<string>();

  for (const remote of remotes) {
    const id = remote.id.trim();
    const name = remote.name.trim();
    if (!id) {
      return "Every remote needs an id.";
    }

    const normalizedId = id.toLowerCase();
    if (seenIds.has(normalizedId)) {
      return `Remote ids must be unique. Duplicate id: ${id}.`;
    }
    seenIds.add(normalizedId);

    if (!name) {
      return `Remote ${id} needs a name.`;
    }

    if (isLocalRemoteId(id)) {
      hasLocalRemote = true;
      continue;
    }

    if (!(remote.host?.trim())) {
      return `Remote ${name} needs a host.`;
    }
    if (remote.port !== null && remote.port !== undefined) {
      if (!Number.isInteger(remote.port) || remote.port <= 0 || remote.port > 65535) {
        return `Remote ${name} has an invalid SSH port.`;
      }
    }
  }

  return hasLocalRemote ? null : "The built-in local remote is required.";
}

export function createSshRemoteDraft(remotes: RemoteConfig[]): RemoteConfig {
  let suffix = remotes.length;
  let id = `ssh-${suffix}`;
  const existingIds = new Set(remotes.map((remote) => remote.id.trim().toLowerCase()));
  while (existingIds.has(id)) {
    suffix += 1;
    id = `ssh-${suffix}`;
  }

  return {
    id,
    name: `SSH Remote ${suffix}`,
    transport: "ssh",
    enabled: true,
    host: "",
    port: 22,
    user: "",
  };
}

export function RemotePreferencesPanel({
  remotes,
  onSaveRemotes,
}: {
  remotes: RemoteConfig[];
  onSaveRemotes: (remotes: RemoteConfig[]) => void;
}) {
  const [draftRemotes, setDraftRemotes] = useState<RemoteConfig[]>(remotes);
  const {
    remoteActionStates,
    remoteSourcePath,
    registerRemote,
    setRemoteSourcePath,
    upgradeRemote,
  } = useRemoteLifecycleActions();

  useEffect(() => {
    setDraftRemotes((current) => (areRemoteConfigsEqual(current, remotes) ? current : remotes));
  }, [remotes]);

  const validationError = useMemo(() => validateRemoteDrafts(draftRemotes), [draftRemotes]);
  const hasChanges = useMemo(
    () => JSON.stringify(draftRemotes) !== JSON.stringify(remotes),
    [draftRemotes, remotes],
  );
  const savedRemoteIds = useMemo(
    () => new Set(remotes.map((remote) => remote.id.trim()).filter(Boolean)),
    [remotes],
  );

  function updateRemote(index: number, patch: Partial<RemoteConfig>) {
    setDraftRemotes((current) =>
      current.map((remote, remoteIndex) =>
        remoteIndex === index ? { ...remote, ...patch } : remote,
      ),
    );
  }

  return (
    <section className="settings-panel-stack">
      <div className="settings-panel-intro">
        <div>
          <p className="session-control-label">Local control plane</p>
          <p className="settings-panel-copy">
            Remote definitions live in the local TermAl server. Projects point at one remote, and SSH-backed execution will route through that mapping.
          </p>
        </div>
      </div>

      <article className="message-card prompt-settings-card remote-settings-card">
        <div className="card-label">Project Routing</div>
        <h3>Remote definitions</h3>
        <div className="remote-settings-list">
          {draftRemotes.map((remote, index) => {
            const isLocal = isLocalRemoteId(remote.id);
            const remoteId = remoteLifecycleKey(remote);
            const actionState = remoteActionStates[remoteId];
            const actionDisabled =
              hasChanges ||
              !savedRemoteIds.has(remoteId) ||
              !remote.enabled ||
              actionState?.status === "pending";
            return (
              <article key={`${remote.id}-${index}`} className="remote-settings-row">
                <div className="remote-settings-row-header">
                  <div>
                    <p className="session-control-label">
                      {isLocal ? "Local remote" : remote.name.trim() || `Remote ${index}`}
                    </p>
                    <p className="settings-panel-copy">{remoteConnectionLabel(remote)}</p>
                  </div>
                  <div className="remote-settings-badges">
                    <span className="remote-settings-badge">{remoteBadgeLabel(remote)}</span>
                    <span className="remote-settings-badge">
                      {remote.enabled || isLocal ? "Enabled" : "Disabled"}
                    </span>
                  </div>
                </div>

                <div className="remote-settings-row-fields">
                  <div className="session-control-group">
                    <label className="session-control-label" htmlFor={`remote-id-${index}`}>
                      Remote id
                    </label>
                    <input
                      id={`remote-id-${index}`}
                      className="themed-input"
                      type="text"
                      value={remote.id}
                      onChange={(event) => updateRemote(index, { id: event.target.value })}
                      disabled={isLocal}
                    />
                  </div>
                  <div className="session-control-group">
                    <label className="session-control-label" htmlFor={`remote-name-${index}`}>
                      Name
                    </label>
                    <input
                      id={`remote-name-${index}`}
                      className="themed-input"
                      type="text"
                      value={remote.name}
                      onChange={(event) => updateRemote(index, { name: event.target.value })}
                      disabled={isLocal}
                    />
                  </div>
                  {!isLocal ? (
                    <>
                      <div className="session-control-group">
                        <label className="session-control-label" htmlFor={`remote-host-${index}`}>
                          Host
                        </label>
                        <input
                          id={`remote-host-${index}`}
                          className="themed-input"
                          type="text"
                          value={remote.host ?? ""}
                          onChange={(event) => updateRemote(index, { host: event.target.value })}
                        />
                      </div>
                      <div className="session-control-group">
                        <label className="session-control-label" htmlFor={`remote-user-${index}`}>
                          User
                        </label>
                        <input
                          id={`remote-user-${index}`}
                          className="themed-input"
                          type="text"
                          value={remote.user ?? ""}
                          onChange={(event) => updateRemote(index, { user: event.target.value })}
                        />
                      </div>
                      <div className="session-control-group">
                        <label className="session-control-label" htmlFor={`remote-port-${index}`}>
                          Port
                        </label>
                        <input
                          id={`remote-port-${index}`}
                          className="themed-input"
                          type="number"
                          min={1}
                          max={65535}
                          value={remote.port ?? 22}
                          onChange={(event) => {
                            const value = event.target.value.trim();
                            updateRemote(index, {
                              port: value ? Number.parseInt(value, 10) : null,
                            });
                          }}
                        />
                      </div>
                      <label className="remote-settings-toggle">
                        <input
                          type="checkbox"
                          checked={remote.enabled}
                          onChange={(event) => updateRemote(index, { enabled: event.target.checked })}
                        />
                        <span>Enabled for projects and sessions</span>
                      </label>
                      <div className="session-control-group">
                        <label className="session-control-label" htmlFor={`remote-source-${index}`}>
                          TermAl checkout path
                        </label>
                        <input
                          id={`remote-source-${index}`}
                          className="themed-input"
                          type="text"
                          value={remoteSourcePath(remote)}
                          onChange={(event) => setRemoteSourcePath(remote, event.target.value)}
                          placeholder="~/src/TermAl"
                        />
                      </div>
                    </>
                  ) : null}
                </div>

                {!isLocal ? (
                  <div className="remote-settings-row-actions">
                    <button
                      className="ghost-button"
                      type="button"
                      onClick={() => void registerRemote(remote)}
                      disabled={actionDisabled || !remoteSourcePath(remote).trim()}
                    >
                      Register TermAl
                    </button>
                    <button
                      className="ghost-button"
                      type="button"
                      onClick={() => void upgradeRemote(remote)}
                      disabled={actionDisabled}
                    >
                      Build / upgrade
                    </button>
                    <button
                      className="ghost-button"
                      type="button"
                      onClick={() => {
                        setDraftRemotes((current) => current.filter((_, remoteIndex) => remoteIndex !== index));
                      }}
                    >
                      Remove
                    </button>
                    {actionState ? (
                      <div
                        className={`session-control-hint remote-action-result ${
                          actionState.status === "error" ? "remote-action-error" : ""
                        }`}
                      >
                        {actionState.message}
                        {actionState.output ? (
                          <pre className="remote-action-output">{actionState.output}</pre>
                        ) : null}
                      </div>
                    ) : null}
                  </div>
                ) : null}
              </article>
            );
          })}
        </div>

        <div className="remote-settings-actions">
          <button
            className="ghost-button"
            type="button"
            onClick={() => {
              setDraftRemotes((current) => [...current, createSshRemoteDraft(current)]);
            }}
          >
            Add SSH remote
          </button>
          <button
            className="ghost-button"
            type="button"
            onClick={() => setDraftRemotes(remotes)}
            disabled={!hasChanges}
          >
            Reset
          </button>
          <button
            className="send-button"
            type="button"
            onClick={() => onSaveRemotes(draftRemotes)}
            disabled={!hasChanges || !!validationError}
          >
            Save remotes
          </button>
        </div>

        <p className="session-control-hint">
          {validationError ??
            "Remote ids become stable project routing keys. If you rename one later, the backend will reject the change while projects still reference the old id."}
        </p>
      </article>
    </section>
  );
}

export function ClaudeApprovalsPreferencesPanel({
  defaultClaudeApprovalMode,
  defaultClaudeEffort,
  defaultClaudeModel,
  onSelectEffort,
  onSelectModel,
  onSelectMode,
  sessions = [],
}: {
  defaultClaudeApprovalMode: ClaudeApprovalMode;
  defaultClaudeEffort: ClaudeEffortLevel;
  defaultClaudeModel: string;
  onSelectEffort: (effort: ClaudeEffortLevel) => void;
  onSelectModel: (model: string) => void;
  onSelectMode: (mode: ClaudeApprovalMode) => void;
  sessions?: readonly Session[];
}) {
  const defaultModelOptions = useMemo(
    () => defaultModelOptionsFromSessions("Claude", sessions, defaultClaudeModel),
    [defaultClaudeModel, sessions],
  );

  return (
    <section className="settings-panel-stack">
      <div className="settings-panel-intro">
        <div>
          <p className="session-control-label">New Claude sessions</p>
          <p className="settings-panel-copy">
            Choose the default Claude model, mode, and effort for sessions created in this window.
          </p>
        </div>
      </div>

      <article className="message-card prompt-settings-card">
        <div className="card-label">Session Default</div>
        <h3>Claude startup settings</h3>
        <div className="prompt-settings-grid">
          <AgentDefaultModelControl
            agent="Claude"
            id="default-claude-model"
            modelOptions={defaultModelOptions.options}
            value={defaultClaudeModel}
            onChange={onSelectModel}
          />
          <div className="session-control-group">
            <label className="session-control-label" htmlFor="default-claude-approval-mode">
              Default Claude mode
            </label>
            <ThemedCombobox
              id="default-claude-approval-mode"
              className="prompt-settings-select"
              value={defaultClaudeApprovalMode}
              options={CLAUDE_APPROVAL_OPTIONS as readonly ComboboxOption[]}
              onChange={(nextValue) => onSelectMode(nextValue as ClaudeApprovalMode)}
            />
          </div>
          <div className="session-control-group">
            <label className="session-control-label" htmlFor="default-claude-effort">
              Default Claude effort
            </label>
            <ThemedCombobox
              id="default-claude-effort"
              className="prompt-settings-select"
              value={defaultClaudeEffort}
              options={CLAUDE_EFFORT_OPTIONS as readonly ComboboxOption[]}
              onChange={(nextValue) => onSelectEffort(nextValue as ClaudeEffortLevel)}
            />
          </div>
          <p className="session-control-hint">
            Ask keeps approval cards, Auto-approve continues through tool requests, and Plan keeps
            Claude read-only. Model settings are used when a new Claude session or delegation
            starts. Existing sessions keep their current model, mode, and effort.
          </p>
        </div>
      </article>
    </section>
  );
}

export function CodexPromptPreferencesPanel({
  defaultApprovalPolicy,
  defaultModel,
  defaultReasoningEffort,
  defaultSandboxMode,
  onSelectApprovalPolicy,
  onSelectModel,
  onSelectReasoningEffort,
  onSelectSandboxMode,
  sessions = [],
}: {
  defaultApprovalPolicy: ApprovalPolicy;
  defaultModel: string;
  defaultReasoningEffort: CodexReasoningEffort;
  defaultSandboxMode: SandboxMode;
  onSelectApprovalPolicy: (policy: ApprovalPolicy) => void;
  onSelectModel: (model: string) => void;
  onSelectReasoningEffort: (effort: CodexReasoningEffort) => void;
  onSelectSandboxMode: (mode: SandboxMode) => void;
  sessions?: readonly Session[];
}) {
  const defaultModelOptions = useMemo(
    () => defaultModelOptionsFromSessions("Codex", sessions, defaultModel),
    [defaultModel, sessions],
  );

  return (
    <section className="settings-panel-stack">
      <div className="settings-panel-intro">
        <div>
          <p className="session-control-label">New Codex sessions</p>
          <p className="settings-panel-copy">
            Choose the default model, sandbox, approval policy, and reasoning effort for Codex
            sessions created in this window.
          </p>
        </div>
      </div>

      <article className="message-card prompt-settings-card">
        <div className="card-label">Session Default</div>
        <h3>Codex prompt settings</h3>
        <div className="prompt-settings-grid">
          <AgentDefaultModelControl
            agent="Codex"
            id="default-codex-model"
            modelOptions={defaultModelOptions.options}
            value={defaultModel}
            onChange={onSelectModel}
          />
          <div className="session-control-group">
            <label className="session-control-label" htmlFor="default-codex-sandbox-mode">
              Default sandbox
            </label>
            <ThemedCombobox
              id="default-codex-sandbox-mode"
              className="prompt-settings-select"
              value={defaultSandboxMode}
              options={SANDBOX_MODE_OPTIONS as readonly ComboboxOption[]}
              onChange={(nextValue) => onSelectSandboxMode(nextValue as SandboxMode)}
            />
          </div>
          <div className="session-control-group">
            <label className="session-control-label" htmlFor="default-codex-approval-policy">
              Default approval policy
            </label>
            <ThemedCombobox
              id="default-codex-approval-policy"
              className="prompt-settings-select"
              value={defaultApprovalPolicy}
              options={APPROVAL_POLICY_OPTIONS as readonly ComboboxOption[]}
              onChange={(nextValue) => onSelectApprovalPolicy(nextValue as ApprovalPolicy)}
            />
          </div>
          <div className="session-control-group">
            <label className="session-control-label" htmlFor="default-codex-reasoning-effort">
              Default reasoning effort
            </label>
            <ThemedCombobox
              id="default-codex-reasoning-effort"
              className="prompt-settings-select"
              value={defaultReasoningEffort}
              options={CODEX_REASONING_EFFORT_OPTIONS as readonly ComboboxOption[]}
              onChange={(nextValue) => onSelectReasoningEffort(nextValue as CodexReasoningEffort)}
            />
          </div>
          <p className="session-control-hint">
            Model settings are used when a new Codex session or delegation starts. Existing
            sessions keep their current model and prompt settings.
          </p>
        </div>
      </article>
    </section>
  );
}

export function CursorPreferencesPanel({
  defaultCursorModel,
  defaultCursorMode,
  onSelectModel,
  onSelectMode,
  sessions = [],
}: {
  defaultCursorModel: string;
  defaultCursorMode: CursorMode;
  onSelectModel: (model: string) => void;
  onSelectMode: (mode: CursorMode) => void;
  sessions?: readonly Session[];
}) {
  const defaultModelOptions = useMemo(
    () => defaultModelOptionsFromSessions("Cursor", sessions, defaultCursorModel),
    [defaultCursorModel, sessions],
  );

  return (
    <section className="settings-panel-stack">
      <div className="settings-panel-intro">
        <div>
          <p className="session-control-label">New Cursor sessions</p>
          <p className="settings-panel-copy">
            Choose the default Cursor model and mode for sessions created in this window.
          </p>
        </div>
      </div>

      <article className="message-card prompt-settings-card">
        <div className="card-label">Session Default</div>
        <h3>Cursor startup settings</h3>
        <div className="prompt-settings-grid">
          <AgentDefaultModelControl
            agent="Cursor"
            id="default-cursor-model"
            modelOptions={defaultModelOptions.options}
            value={defaultCursorModel}
            onChange={onSelectModel}
          />
          <div className="session-control-group">
            <label className="session-control-label" htmlFor="default-cursor-mode">
              Default Cursor mode
            </label>
            <ThemedCombobox
              id="default-cursor-mode"
              className="prompt-settings-select"
              value={defaultCursorMode}
              options={CURSOR_MODE_OPTIONS as readonly ComboboxOption[]}
              onChange={(nextValue) => onSelectMode(nextValue as CursorMode)}
            />
          </div>
          <p className="session-control-hint">
            Model settings are used when a new Cursor session or delegation starts. Existing
            sessions keep their current model and mode.
          </p>
        </div>
      </article>
    </section>
  );
}

const NEON_STARTUP_EFFORT_OPTIONS: readonly SessionModelOption[] = [
  { value: "low", label: "Low" },
  { value: "medium", label: "Medium" },
  { value: "high", label: "High" },
  { value: "xhigh", label: "Extra" },
];

export function GeminiPreferencesPanel({
  defaultGeminiApprovalMode,
  defaultGeminiModel,
  defaultGeminiEffort = "auto",
  onSelectEffort,
  onSelectApprovalMode,
  onSelectModel,
  sessions = [],
}: {
  defaultGeminiApprovalMode: GeminiApprovalMode;
  defaultGeminiModel: string;
  defaultGeminiEffort?: string;
  onSelectEffort?: (value: string) => void;
  onSelectApprovalMode: (mode: GeminiApprovalMode) => void;
  onSelectModel: (model: string) => void;
  sessions?: readonly Session[];
}) {
  const defaultModelOptions = useMemo(
    () => defaultModelOptionsFromSessions("Gemini", sessions, defaultGeminiModel),
    [defaultGeminiModel, sessions],
  );

  const effortOptions = useMemo(() => {
    const followsProvider = defaultGeminiModel === "default" || defaultGeminiModel === "auto";
    const matchingSessions = sessions.filter(session =>
      session.agent === "Gemini" && (followsProvider || session.model === defaultGeminiModel));
    const hasCatalog = matchingSessions.some(({ geminiReasoning }) =>
      geminiReasoning?.catalogObserved || geminiReasoning?.options?.length);
    if (defaultGeminiModel === "gemini-4-neon" && !hasCatalog) {
      return NEON_STARTUP_EFFORT_OPTIONS;
    }
    const advertised = matchingSessions
      .flatMap(session => session.geminiReasoning?.options ?? [])
      .filter(option => option.value !== "auto" && option.value !== "default");
    return [...new Map(advertised.map(option => [option.value, option])).values()];
  }, [defaultGeminiModel, sessions]);
  const unavailableEffort = defaultGeminiEffort !== "auto" &&
    !effortOptions.some(option => option.value === defaultGeminiEffort);

  return (
    <section className="settings-panel-stack">
      <div className="settings-panel-intro">
        <div>
          <p className="session-control-label">New Gemini sessions</p>
          <p className="settings-panel-copy">
            Choose the default model, reasoning effort, and approval mode for new Gemini sessions.
          </p>
        </div>
      </div>

      <article className="message-card prompt-settings-card">
        <div className="card-label">Session Default</div>
        <h3>Gemini startup settings</h3>
        <div className="prompt-settings-grid">
          <AgentDefaultModelControl
            agent="Gemini"
            id="default-gemini-model"
            modelOptions={defaultModelOptions.options}
            value={defaultGeminiModel}
            onChange={onSelectModel}
          />
          <div className="session-control-group">
            <label className="session-control-label" htmlFor="default-gemini-effort">
              Default Gemini reasoning effort
            </label>
            <ThemedCombobox
              id="default-gemini-effort"
              className="prompt-settings-select"
              value={defaultGeminiEffort}
              options={[
                { value: "auto", label: "Provider default" },
                ...effortOptions.map(option => ({ ...option, description: option.description ?? undefined })),
                ...(unavailableEffort ? [{ value: defaultGeminiEffort, label: "Saved effort unavailable", disabled: true }] : []),
              ]}
              disabled={!onSelectEffort || (effortOptions.length === 0 && !unavailableEffort)}
              onChange={value => onSelectEffort?.(value)}
            />
            <p className="session-control-hint">
              {unavailableEffort ? "Gemini has not advertised the saved effort for the default model. New sessions fall back when it is unavailable."
                : effortOptions === NEON_STARTUP_EFFORT_OPTIONS ? "Expected Neon levels. Gemini confirms available choices when the session starts."
                : effortOptions.length === 0 ? "Refresh a Gemini session's model options to discover reasoning choices."
                  : "New sessions use this effort when their model supports it."}
            </p>
          </div>
          <div className="session-control-group">
            <label className="session-control-label" htmlFor="default-gemini-approval-mode">
              Default Gemini approvals
            </label>
            <ThemedCombobox
              id="default-gemini-approval-mode"
              className="prompt-settings-select"
              value={defaultGeminiApprovalMode}
              options={GEMINI_APPROVAL_OPTIONS as readonly ComboboxOption[]}
              onChange={(nextValue) => onSelectApprovalMode(nextValue as GeminiApprovalMode)}
            />
          </div>
          <p className="session-control-hint">
            Model settings are used when a new Gemini session or delegation starts. Existing
            sessions keep their current model and approval mode.
          </p>
        </div>
      </article>
    </section>
  );
}

export const OPENCODE_APPROVAL_OPTIONS = [
  { label: "Ask", value: "ask", description: "Show tool permission requests" },
  { label: "Auto-approve", value: "auto-approve", description: "Approve individual tool requests automatically" },
] satisfies readonly { label: string; value: OpenCodeApprovalMode; description: string }[];

export function OpenCodePreferencesPanel({
  defaultOpenCodeModel,
  defaultOpenCodeApprovalMode,
  onSelectApprovalMode,
  onSelectModel,
  sessions = [],
}: {
  defaultOpenCodeModel: string;
  defaultOpenCodeApprovalMode: OpenCodeApprovalMode;
  onSelectApprovalMode: (mode: OpenCodeApprovalMode) => void;
  onSelectModel: (model: string) => void;
  sessions?: readonly Session[];
}) {
  const defaultModelOptions = useMemo(
    () => defaultModelOptionsFromSessions("OpenCode", sessions, defaultOpenCodeModel),
    [defaultOpenCodeModel, sessions],
  );

  return (
    <section className="settings-panel-stack">
      <div className="settings-panel-intro">
        <div>
          <p className="session-control-label">New OpenCode sessions</p>
          <p className="settings-panel-copy">
            Choose the initial OpenCode model selection. Auto leaves the agent authoritative.
          </p>
        </div>
      </div>
      <article className="message-card prompt-settings-card">
        <div className="card-label">Session Default</div>
        <h3>OpenCode startup settings</h3>
        <div className="prompt-settings-grid">
          <AgentDefaultModelControl
            agent="OpenCode"
            id="default-opencode-model"
            modelOptions={defaultModelOptions.options}
            value={defaultOpenCodeModel}
            onChange={onSelectModel}
          />
          <div className="session-control-group">
            <label className="session-control-label" htmlFor="default-opencode-approval">Approval mode</label>
            <ThemedCombobox id="default-opencode-approval"
              value={defaultOpenCodeApprovalMode}
              options={OPENCODE_APPROVAL_OPTIONS}
              onChange={(value) => {
                const option = OPENCODE_APPROVAL_OPTIONS.find((option) => option.value === value);
                if (option) onSelectApprovalMode(option.value);
              }} />
            <p className="session-control-hint">Default for new sessions, including agent-created OpenCode delegations. Auto-approve allows tool operations, not answers to human questions.</p>
          </div>
          <p className="session-control-hint">
            OpenCode discovers its available models and modes after the session starts. Explicit
            TermAl selections are re-applied before prompts; unavailable saved values visibly
            fall back to Auto.
          </p>
        </div>
      </article>
    </section>
  );
}
