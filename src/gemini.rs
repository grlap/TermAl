// Antigravity CLI boundary for the Gemini harness: native executable discovery
// and launch arguments only. The shared ACP adapter owns the protocol.
// Authentication and settings belong to the CLI; never inspect or rewrite them.

#[cfg(test)]
use crate::acp::TEST_GEMINI_BEFORE_RESET_SAVE;
use crate::acp::{
    GeminiConfigNotSent, GeminiConfigRefreshDeferred, GeminiPromptDeferred, GeminiPromptDiscovery,
    GeminiRefreshBudget, acp_json_rpc_response_error, send_acp_config_request,
};
use crate::acp_opencode_config::{
    acp_model_options, acp_session_config_options, current_acp_config_option_value,
    has_acp_config_option_list, matching_acp_config_option_value,
};
use crate::host_command::Command;
use crate::persist::SQLITE_BUSY_TIMEOUT;
use crate::runtime::{
    AcpJsonRpcError, AcpPendingRequestMap, AcpResponseError, AcpRuntimeState, GeminiConfigReply,
};
use crate::session_runtime::{AcpAgent, RuntimeToken};
use crate::sse_broadcast::PersistDispatchOutcome;
use crate::state::{AppState, SessionRecord, StateInner};
use crate::wire::{Agent, ApiError, GeminiApprovalMode, SessionModelOption, SessionStatus};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

pub(crate) const GEMINI_PROVIDER_DEFAULT_EFFORT: &str = "auto";
const MAX_GEMINI_EFFORT_CHARS: usize = 128;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GeminiConversationState {
    pub(crate) external_id: String,
    pub(crate) model_override_applied: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) confirmed_reset: Option<GeminiResetConfirmation>,
    pub(crate) guidance_owed: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GeminiResetConfirmation {
    pub(crate) selection: String,
    pub(crate) resolved_model: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GeminiReasoning {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) requested: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) inherited: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) current: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) options: Vec<SessionModelOption>,
    #[serde(default, skip_serializing_if = "catalog_not_observed")]
    pub(crate) catalog_observed: bool,
}

fn catalog_not_observed(observed: &bool) -> bool {
    !observed
}

impl GeminiReasoning {
    pub(crate) fn is_empty(&self) -> bool {
        self.requested.is_none()
            && self.inherited.is_none()
            && self.current.is_none()
            && self.options.is_empty()
            && !self.catalog_observed
    }

    pub(crate) fn clear_observation(&mut self) {
        self.catalog_observed = false;
        self.current = None;
        self.options.clear();
    }
}

pub(crate) fn default_gemini_effort_preference() -> String {
    GEMINI_PROVIDER_DEFAULT_EFFORT.to_owned()
}

pub(crate) fn normalize_gemini_effort(value: &str) -> Result<String, ApiError> {
    let value = value.trim();
    if value.is_empty()
        || value.chars().count() > MAX_GEMINI_EFFORT_CHARS
        || value.chars().any(char::is_control)
    {
        return Err(ApiError::bad_request("Invalid Gemini reasoning effort"));
    }
    Ok(value.to_owned())
}

pub(crate) fn resolve_gemini_executable() -> Option<PathBuf> {
    resolve_gemini_executable_with(
        std::env::var_os("PATH").as_deref(),
        std::env::var_os("LOCALAPPDATA").as_deref().map(FsPath::new),
    )
}

pub(crate) fn resolve_gemini_executable_with(
    path: Option<&std::ffi::OsStr>,
    local_app_data: Option<&FsPath>,
) -> Option<PathBuf> {
    let name = if cfg!(windows) { "agy.exe" } else { "agy" };
    let mut directories: Vec<PathBuf> = path
        .map(std::env::split_paths)
        .into_iter()
        .flatten()
        .collect();
    // The native Windows installer can update PATH after this host starts.
    if cfg!(windows) {
        if let Some(local_app_data) = local_app_data {
            directories.push(local_app_data.join("agy").join("bin"));
        }
    }
    directories.into_iter().find_map(|dir| {
        let candidate = dir.join(name);
        if !candidate.is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if candidate.metadata().ok()?.permissions().mode() & 0o111 == 0 {
                return None;
            }
        }
        fs::canonicalize(candidate).ok()
    })
}

pub(crate) fn gemini_acp_command(
    executable: Option<PathBuf>,
    approval_mode: Option<GeminiApprovalMode>,
) -> Result<Command> {
    let executable = executable.context(
        "Antigravity CLI was not found; install native agy on PATH (or in %LOCALAPPDATA%/agy/bin on Windows)",
    )?;
    let mut command = Command::new(executable);
    command.arg("acp");
    match approval_mode.unwrap_or(GeminiApprovalMode::Default) {
        GeminiApprovalMode::Default => {}
        GeminiApprovalMode::Yolo => {
            command.arg("--dangerously-skip-permissions");
        }
        GeminiApprovalMode::AutoEdit => {
            command.args(["--mode", "accept-edits"]);
        }
        GeminiApprovalMode::Plan => {
            command.args(["--mode", "plan"]);
        }
    }
    Ok(command)
}

// Cached sign-in is consumed by agy itself. Only noninteractive methods with
// explicit process environment and an exact advertisement may be selected.
pub(crate) fn agy_auth_method(initialize: &Value) -> Option<String> {
    let present = |key| std::env::var_os(key).is_some_and(|value| !value.is_empty());
    agy_auth_method_with(
        initialize,
        present("GEMINI_API_KEY"),
        present("GOOGLE_CLOUD_PROJECT") && present("GOOGLE_CLOUD_LOCATION"),
    )
}

pub(crate) fn agy_auth_method_with(
    initialize: &Value,
    api_key: bool,
    platform: bool,
) -> Option<String> {
    let methods = initialize.get("authMethods")?.as_array()?;
    [("gemini-api-key", api_key), ("agent-platform", platform)]
        .into_iter()
        .find(|(id, configured)| {
            *configured
                && methods
                    .iter()
                    .any(|method| method["id"].as_str() == Some(*id))
        })
        .map(|(id, _)| id.to_owned())
}

fn gemini_config_options(config: &Value) -> Option<&[Value]> {
    config
        .get("configOptions")
        .or_else(|| config.get("config_options"))?
        .as_array()
        .map(Vec::as_slice)
}

fn gemini_effort_config_id(config: &Value) -> Option<&str> {
    gemini_config_options(config)?.iter().find_map(|entry| {
        let id = entry.get("id")?.as_str()?;
        let category = entry.get("category").and_then(Value::as_str);
        let label = entry.get("name").and_then(Value::as_str);
        (entry.get("type").and_then(Value::as_str) == Some("select")
            && id.len() <= MAX_GEMINI_EFFORT_CHARS
            && !id.is_empty()
            && !id.chars().any(char::is_control)
            && (category == Some("thought_level")
                || label.is_some_and(|label| label.eq_ignore_ascii_case("Thinking level"))))
        .then_some(id)
    })
}

fn gemini_effort_observation(config: &Value) -> (Option<String>, Vec<SessionModelOption>) {
    let Some(id) = gemini_effort_config_id(config) else {
        return (None, Vec::new());
    };
    let options = acp_session_config_options(config, id, Some(MAX_GEMINI_EFFORT_CHARS));
    let current = current_acp_config_option_value(config, id)
        .filter(|value| options.iter().any(|option| &option.value == value));
    (current, options)
}

pub(crate) fn gemini_model_is_provider_default(model: &str) -> bool {
    model.is_empty() || gemini_reset_wire_value(model)
}

fn gemini_current_model(config: &Value) -> Option<String> {
    current_acp_config_option_value(config, "model").filter(|value| !value.trim().is_empty())
}

fn gemini_model_selector(config: &Value) -> Option<&Value> {
    gemini_config_options(config)?
        .iter()
        .find(|entry| entry["id"] == "model")
}

fn gemini_has_model_selector(config: &Value) -> bool {
    gemini_model_selector(config).is_some()
}

pub(crate) fn gemini_reset_wire_value(value: &str) -> bool {
    value.eq_ignore_ascii_case("auto") || value.eq_ignore_ascii_case("default")
}

fn gemini_advertised_reset(config: &Value, selection: &str) -> Option<String> {
    let options = gemini_model_selector(config)?.get("options")?.as_array()?;
    // A concrete model may have the display label "Default".
    let aliases = if selection.eq_ignore_ascii_case("default") {
        ["default", "auto"]
    } else {
        ["auto", "default"]
    };
    aliases.iter().find_map(|alias| {
        options
            .iter()
            .filter_map(|option| option["value"].as_str())
            .find(|value| value.eq_ignore_ascii_case(alias))
            .map(str::to_owned)
    })
}

fn gemini_has_effort_catalog(config: &Value) -> bool {
    gemini_effort_config_id(config).is_some_and(|id| has_acp_config_option_list(config, id))
}

/// Model evidence from one ACP request. Multiple distinct models (or a model
/// selector without a current value) contradict any saved single-model proof.
#[derive(Default, PartialEq)]
pub(crate) enum GeminiObservedModels {
    #[default]
    None,
    One(String),
    Inconsistent,
}

impl GeminiObservedModels {
    pub(crate) fn observe(&mut self, config: &Value) {
        if !gemini_has_model_selector(config) {
            return;
        }
        *self = match (gemini_current_model(config), &*self) {
            (Some(model), Self::None) => Self::One(model),
            (Some(model), Self::One(previous)) if model == *previous => Self::One(model),
            _ => Self::Inconsistent,
        };
    }

    pub(crate) fn from_config(config: &Value) -> Self {
        let mut models = Self::None;
        models.observe(config);
        models
    }
}

#[derive(Default)]
pub(crate) enum GeminiDefaultReset {
    #[default]
    NotRequested,
    // A saved ACK authorizes only the model that Gemini actually resolved.
    // Wait for this runtime's catalog before reusing it.
    Restoring(GeminiResetConfirmation),
    Unconfirmed {
        selection: String,
    },
    // Received by the stdout reader, subject to revocation before the writer
    // consumes the reply and clears the durable override.
    ReplyObserved(GeminiResetConfirmation),
    Confirmed(GeminiResetConfirmation),
}

pub(crate) struct GeminiEffortSetter {
    model: Option<String>,
    selector: String,
    value: String,
}

impl AcpRuntimeState {
    // The stdout reader processes refusals and catalog notifications in wire order.
    pub(crate) fn receive_gemini_effort_refusal(
        &mut self,
        external_id: &str,
        error: &AcpJsonRpcError,
    ) -> bool {
        let Some(setter) = &self.gemini_pending_effort else {
            return false;
        };
        if self.current_session_id.as_deref() != Some(external_id)
            || !gemini_unsupported_effort(error, &setter.selector, &setter.value)
        {
            return false;
        }
        if self.gemini_config.as_ref().is_some_and(|config| {
            gemini_current_model(config) == setter.model
                && gemini_effort_config_id(config) == Some(setter.selector.as_str())
        }) {
            self.gemini_rejected_efforts.insert(setter.value.clone());
        }
        true
    }

    fn gemini_default_observation_settled(&self, config: &Value, selection: &str) -> bool {
        if self.gemini_model_override_applied
            || matches!(
                self.gemini_default_reset,
                GeminiDefaultReset::ReplyObserved(_) | GeminiDefaultReset::Restoring(_)
            )
        {
            return false;
        }
        if let GeminiDefaultReset::Confirmed(proof) = &self.gemini_default_reset {
            return proof.selection.eq_ignore_ascii_case(selection);
        }
        gemini_advertised_reset(config, selection).map_or(
            matches!(self.gemini_default_reset, GeminiDefaultReset::NotRequested),
            |reset| gemini_current_model(config).as_deref() == Some(reset.as_str()),
        )
    }

    pub(crate) fn discard_gemini_continuation(&mut self) {
        // Matching updates during load belong to that attempt until its
        // reply succeeds. A failed attempt cannot supply admission evidence.
        self.current_session_id = None;
        self.gemini_pending_effort = None;
        self.gemini_config = None;
        self.gemini_rejected_efforts.clear();
        self.gemini_default_reset = GeminiDefaultReset::NotRequested;
        self.gemini_model_override_applied = false;
        self.gemini_model_only_discovery_complete = false;
        self.gemini_config_generation = self.gemini_config_generation.wrapping_add(1);
    }

    pub(crate) fn accepts_gemini_config_update(&self, update: &Value) -> bool {
        has_acp_config_option_list(update, "model")
            || (self
                .gemini_config
                .as_ref()
                .is_none_or(|previous| !gemini_has_model_selector(previous))
                && !gemini_has_model_selector(update)
                && gemini_effort_config_id(update).is_some_and(|id| {
                    has_acp_config_option_list(update, id)
                        && current_acp_config_option_value(update, id).is_some()
                }))
    }

    fn restore_gemini_reset(&mut self, saved: GeminiResetConfirmation) {
        self.gemini_default_reset = GeminiDefaultReset::Restoring(saved);
        let current = self.gemini_config.as_ref().and_then(gemini_current_model);
        self.reconcile_gemini_reset_model(current.as_deref());
    }

    fn reconcile_gemini_reset_model(&mut self, current: Option<&str>) {
        if let GeminiDefaultReset::Restoring(saved) = &self.gemini_default_reset {
            if let Some(current) = current {
                self.gemini_default_reset = if current == saved.resolved_model {
                    GeminiDefaultReset::Confirmed(saved.clone())
                } else {
                    GeminiDefaultReset::Unconfirmed {
                        selection: saved.selection.clone(),
                    }
                };
            }
            return;
        }
        if let GeminiDefaultReset::Confirmed(saved) | GeminiDefaultReset::ReplyObserved(saved) =
            &self.gemini_default_reset
            && current != Some(saved.resolved_model.as_str())
        {
            self.gemini_default_reset = GeminiDefaultReset::Unconfirmed {
                selection: saved.selection.clone(),
            };
        }
    }

    pub(crate) fn store_gemini_config(&mut self, config: Value) {
        let changed = self.gemini_config.as_ref().and_then(gemini_config_options)
            != gemini_config_options(&config);
        self.reconcile_gemini_reset_model(gemini_current_model(&config).as_deref());
        if self.gemini_model_only_discovery_complete
            && (gemini_has_effort_catalog(&config)
                || self.gemini_config.as_ref().and_then(gemini_current_model)
                    != gemini_current_model(&config))
        {
            self.gemini_model_only_discovery_complete = false;
        }
        if changed {
            self.gemini_config_generation = self.gemini_config_generation.wrapping_add(1);
        }
        if !self.gemini_rejected_efforts.is_empty() {
            let previous = self.gemini_config.as_ref();
            let (old_effort, old_choices) =
                previous.map(gemini_effort_observation).unwrap_or_default();
            let (effort, choices) = gemini_effort_observation(&config);
            if previous.and_then(gemini_current_model) != gemini_current_model(&config)
                || previous.and_then(gemini_effort_config_id) != gemini_effort_config_id(&config)
                || old_choices != choices
            {
                self.gemini_rejected_efforts.clear();
            } else if effort != old_effort
                && let Some(effort) = effort
            {
                self.gemini_rejected_efforts.remove(&effort);
            }
        }
        self.gemini_config = Some(config);
        if changed && let Some(tx) = &self.gemini_config_notification_tx {
            let _ = tx.try_send(());
        }
    }

    // A scoped catalog remains provider evidence even if saving its
    // revocation fails. Reconcile the live proof before reporting the error.
    pub(crate) fn store_gemini_conversation_config(
        &mut self,
        config: &Value,
        observed: std::result::Result<Option<GeminiConversationState>, AcpResponseError>,
    ) -> std::result::Result<(), AcpResponseError> {
        match &observed {
            Ok(Some(row)) if row.model_override_applied => {
                self.gemini_model_override_applied = true
            }
            Err(_) => self.gemini_model_override_applied = true,
            _ => {}
        }
        self.store_gemini_config(config.clone());
        observed.map(|_| ())
    }

    pub(crate) fn receive_gemini_config_reply(
        &mut self,
        scope: GeminiConfigReply,
        reply: &Value,
        mut observe_conversation: impl FnMut(
            &str,
            &GeminiObservedModels,
        ) -> std::result::Result<
            Option<GeminiConversationState>,
            AcpResponseError,
        >,
    ) -> std::result::Result<(), AcpResponseError> {
        let reply_id = reply.get("sessionId").and_then(Value::as_str);
        let reset_reply = matches!(scope, GeminiConfigReply::ModelReset(_));
        let setup_reply = matches!(
            scope,
            GeminiConfigReply::NewSession | GeminiConfigReply::Continuation { .. }
        );
        let mut observed_models = GeminiObservedModels::None;
        let external_id = match scope {
            GeminiConfigReply::NewSession => Some(
                reply_id
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| {
                        AcpResponseError::Transport(
                            "Gemini ACP session/new did not return a session id".to_owned(),
                        )
                    })?
                    .to_owned(),
            ),
            GeminiConfigReply::Continuation {
                external_id: expected,
                models,
            } => {
                observed_models = models;
                if reply_id.is_some_and(|actual| actual != expected.as_str()) {
                    return Err(AcpResponseError::Transport(
                        "Gemini ACP continuation returned a different session id".to_owned(),
                    ));
                }
                Some(expected)
            }
            GeminiConfigReply::ModelReset(expected) | GeminiConfigReply::Setter(expected) => {
                if self.current_session_id.as_deref() != Some(expected.as_str())
                    || reply_id.is_some_and(|actual| actual != expected.as_str())
                {
                    return Err(AcpResponseError::Transport(
                        "Gemini ACP config reply belongs to another session".to_owned(),
                    ));
                }
                None
            }
        };
        if let Some(id) = external_id {
            // Bind before returning to the reader loop so the next notification
            // has an owner even if the writer hasn't consumed this reply.
            if self.current_session_id.as_ref() != Some(&id) {
                if self.current_session_id.is_some() {
                    self.gemini_config = None;
                    self.gemini_rejected_efforts.clear();
                }
                let saved = observe_conversation(&id, &observed_models)?;
                self.gemini_model_override_applied = saved
                    .as_ref()
                    .is_some_and(|conversation| conversation.model_override_applied);
                self.gemini_default_reset = GeminiDefaultReset::NotRequested;
                if let Some(proof) = saved
                    .filter(|row| !row.model_override_applied)
                    .and_then(|row| row.confirmed_reset)
                {
                    self.restore_gemini_reset(proof);
                }
                self.gemini_model_only_discovery_complete = false;
                self.gemini_config_generation = self.gemini_config_generation.wrapping_add(1);
                self.gemini_pending_effort = None;
            }
            self.current_session_id = Some(id);
        }
        if gemini_config_options(reply).is_some_and(|options| !setup_reply || !options.is_empty()) {
            let observed = match self.current_session_id.as_deref() {
                Some(id) => observe_conversation(id, &GeminiObservedModels::from_config(reply)),
                None => Ok(None),
            };
            self.store_gemini_conversation_config(reply, observed)?;
        }
        if reset_reply
            && let GeminiDefaultReset::Unconfirmed { selection } = &self.gemini_default_reset
            && let Some(resolved_model) = gemini_current_model(reply)
        {
            self.gemini_default_reset =
                GeminiDefaultReset::ReplyObserved(GeminiResetConfirmation {
                    selection: selection.clone(),
                    resolved_model,
                });
        }
        Ok(())
    }
}

fn gemini_unsupported_effort(error: &AcpJsonRpcError, id: &str, value: &str) -> bool {
    if error.code != Some(-32602) {
        return false;
    }
    let data = error.data.as_ref();
    if data.and_then(|data| data["configId"].as_str()) != Some(id)
        || data.and_then(|data| data["value"].as_str()) != Some(value)
    {
        return false;
    }
    let message = error.message.to_ascii_lowercase();
    let message = message
        .trim_start()
        .strip_prefix("invalid params: ")
        .unwrap_or(message.trim_start());
    let reason = data.and_then(|data| data.get("reason"));
    if reason.is_some_and(|reason| reason.as_str() != Some("unsupported_value")) {
        return false;
    }
    message.starts_with("unsupported value")
        || message.starts_with("unsupported config option value")
        || (message == "invalid params" && reason.is_some())
}

pub(crate) fn configure_gemini_acp_session(
    writer: &mut impl Write,
    pending: &AcpPendingRequestMap,
    state: &AppState,
    session_id: &str,
    external_id: &str,
    runtime: &Arc<Mutex<AcpRuntimeState>>,
    token: Option<&RuntimeToken>,
    model: &str,
    apply_effort: bool,
    refresh_budget: Option<&GeminiRefreshBudget>,
    discovery: Option<&GeminiPromptDiscovery<'_>>,
) -> Result<u64> {
    const MAX_SETTERS: usize = 4;
    let provider_default = gemini_model_is_provider_default(model);
    let mut model_set_to = None::<String>;
    let mut sent = 0;
    let mut discovery_open = discovery;
    let publish_alternatives = |cache: &mut AcpRuntimeState| -> Result<()> {
        if cache.current_session_id.as_deref() != Some(external_id) {
            return Err(GeminiPromptDeferred::ConfigChanged.into());
        }
        if let Some(config) = &cache.gemini_config {
            publish_gemini_refresh(refresh_budget, || {
                state.observe_gemini_acp_config(
                    session_id,
                    token,
                    Some(model),
                    config,
                    false,
                    cache,
                )
            })?;
            if !apply_effort {
                cache.gemini_refresh_active = false;
            }
        }
        Ok(())
    };
    loop {
        if let Some(budget) = refresh_budget {
            budget.remaining()?;
        }
        if !apply_effort
            && let Some(token) = token
            && !state.gemini_refresh_is_current(session_id, token, model)
        {
            return Err(GeminiConfigRefreshDeferred.into());
        }
        let mut cache = runtime.lock().expect("ACP runtime state mutex poisoned");
        if !apply_effort {
            if cache.current_session_id.as_deref() != Some(external_id) {
                return Err(GeminiConfigRefreshDeferred.into());
            }
            if cache.gemini_config.is_none() {
                cache.gemini_refresh_active = false;
                let Some(discovery) = discovery_open else {
                    bail!("Gemini did not report a configuration catalog");
                };
                drop(cache);
                if !discovery.wait()? {
                    discovery_open = None;
                }
                continue;
            }
            // Before reconciliation owns a catalog, the reader can publish
            // unsolicited observations normally. This keeps a notification
            // racing the discovery deadline from being hidden by the refresh.
            cache.gemini_refresh_active = true;
        }
        if let Some(row) = state.settled_gemini_conversation(session_id, external_id)? {
            cache.gemini_model_override_applied = row.model_override_applied;
            if provider_default
                && !row.model_override_applied
                && matches!(cache.gemini_default_reset, GeminiDefaultReset::NotRequested)
                && let Some(proof) = row.confirmed_reset
            {
                cache.restore_gemini_reset(proof);
            }
        }
        if !provider_default {
            cache.gemini_default_reset = GeminiDefaultReset::NotRequested;
        } else if matches!(&cache.gemini_default_reset, GeminiDefaultReset::Confirmed(saved) | GeminiDefaultReset::ReplyObserved(saved) | GeminiDefaultReset::Restoring(saved) if !saved.selection.eq_ignore_ascii_case(model))
        {
            cache.gemini_default_reset = GeminiDefaultReset::Unconfirmed {
                selection: model.to_owned(),
            };
        }
        // Keep the reader's evidence until the owning row is acknowledged. A
        // later command can finish the save even if the reset option disappeared.
        if matches!(
            cache.gemini_default_reset,
            GeminiDefaultReset::ReplyObserved(_)
        ) {
            let mut protected_row = None;
            if let Some(token) = token {
                drop(cache);
                let timeout = match refresh_budget {
                    Some(budget) => budget.remaining()?.min(SQLITE_BUSY_TIMEOUT),
                    None => SQLITE_BUSY_TIMEOUT,
                };
                // Even a legacy row must require a reset until the proof reaches
                // SQLite. A restart can occur between these two writes.
                #[cfg(test)]
                if let Some(hook) = TEST_GEMINI_BEFORE_RESET_SAVE.with(|slot| slot.take()) {
                    hook();
                }
                protected_row = state
                    .save_gemini_conversation(
                        session_id,
                        token,
                        external_id,
                        true,
                        None,
                        None,
                        timeout,
                    )
                    .map_err(GeminiPromptDeferred::from_persistence)?;
                cache = runtime.lock().expect("ACP runtime state mutex poisoned");
            }
            if cache.current_session_id.as_deref() != Some(external_id) {
                return Err(GeminiPromptDeferred::ConfigChanged.into());
            }
            if let GeminiDefaultReset::ReplyObserved(proof) = &cache.gemini_default_reset {
                if let (Some(token), Some(row)) = (token, protected_row.as_ref()) {
                    state.save_confirmed_gemini_reset(
                        session_id,
                        token,
                        row,
                        proof.clone(),
                        refresh_budget.map(|budget| (budget, model)),
                    )?;
                }
                cache.gemini_default_reset = GeminiDefaultReset::Confirmed(proof.clone());
                cache.gemini_model_override_applied = false;
            } else {
                publish_alternatives(&mut cache)?;
                return Err(GeminiPromptDeferred::ModelResetUnsettled.into());
            }
        }
        let config = cache.gemini_config.as_ref();
        let resetting_override = provider_default && cache.gemini_model_override_applied;
        let current_model = config.and_then(gemini_current_model);
        let requested_model = match &model_set_to {
            // An advertised default can resolve to a concrete provider model.
            Some(_) if provider_default => {
                if !matches!(cache.gemini_default_reset, GeminiDefaultReset::Confirmed(_)) {
                    publish_alternatives(&mut cache)?;
                    return Err(GeminiPromptDeferred::ModelResetUnsettled.into());
                }
                None
            }
            Some(value) => Some(value.clone()),
            None if matches!(cache.gemini_default_reset, GeminiDefaultReset::Confirmed(_)) => None,
            None if provider_default => {
                config.and_then(|config| gemini_advertised_reset(config, model))
            }
            None => config
                .and_then(|config| matching_acp_config_option_value(config, "model", model))
                .or_else(|| Some(model.to_owned())),
        };
        if let Some(value) = requested_model
            .as_ref()
            .filter(|value| resetting_override || current_model.as_ref() != Some(*value))
        {
            if model_set_to.is_some() {
                bail!("Gemini changed the model after acknowledging the selected model");
            }
            if sent == MAX_SETTERS {
                break;
            }
            sent += 1;
            // Once a model frame may have reached Gemini, either a prompt or a
            // refresh can lose the reply. Keep the conversation resettable.
            let needs_marker = !cache.gemini_model_override_applied;
            let reservation = (needs_marker && token.is_some()).then(Uuid::new_v4);
            // An unbound explicit choice still needs protection at promotion.
            // A default reset only needs it for an already bound conversation.
            let mut protect_override = needs_marker && !provider_default;
            drop(cache);
            if let (Some(token), Some(operation)) = (token, reservation) {
                let timeout = match refresh_budget {
                    Some(budget) => budget.remaining()?.min(SQLITE_BUSY_TIMEOUT),
                    None => SQLITE_BUSY_TIMEOUT,
                };
                match state.save_gemini_conversation(
                    session_id,
                    token,
                    external_id,
                    true,
                    None,
                    Some(operation),
                    timeout,
                ) {
                    Ok(Some(_)) => protect_override = true,
                    Ok(None) => {}
                    Err(error) => {
                        // No setter was sent. Release only our reservation and report
                        // the save failure even if the requested model has changed.
                        if let Err(cleanup) = state.settle_gemini_override_reservation(
                            session_id,
                            operation,
                            external_id,
                            true,
                        ) {
                            return Err(error
                                .context(format!(
                                    "Gemini reservation cleanup also failed: {cleanup:#}"
                                ))
                                .context(GeminiPromptDeferred::ConversationNotDurable));
                        }
                        return Err(GeminiPromptDeferred::from_persistence(error));
                    }
                }
            }
            let mut known_unsent = true;
            let reply = (|| -> Result<Value> {
                let mut cache = runtime.lock().expect("ACP runtime state mutex poisoned");
                if cache.current_session_id.as_deref() != Some(external_id)
                    || token.is_some_and(|token| !state.gemini_setter_is_current(session_id, token))
                {
                    return Err(GeminiPromptDeferred::ConfigChanged.into());
                }
                if !apply_effort
                    && let Some(token) = token
                    && !state.gemini_refresh_is_current(session_id, token, model)
                {
                    return Err(GeminiConfigRefreshDeferred.into());
                }
                if protect_override {
                    cache.gemini_model_override_applied = true;
                }
                if provider_default {
                    // The reader may publish a newer catalog before this writer
                    // sees the setter reply. Keep its reasoning private until confirmed.
                    cache.gemini_default_reset = GeminiDefaultReset::Unconfirmed {
                        selection: model.to_owned(),
                    };
                }
                drop(cache);
                known_unsent = false;
                set_gemini_acp_config(writer, pending, external_id, "model", value, refresh_budget)
            })()
            .and_then(|reply| {
                let current = gemini_current_model(&reply);
                if provider_default && current.is_none() {
                    return Err(GeminiPromptDeferred::ModelResetUnsettled.into());
                }
                if !provider_default && current.as_deref() != Some(value.as_str()) {
                    bail!("Gemini did not acknowledge the selected model");
                }
                Ok(reply)
            });
            // Invalid parameters or an unknown method are pre-execution refusals.
            // An internal/server error can follow an actual model change.
            let undo = reply.as_ref().is_err_and(|error| {
                known_unsent
                    || error.is::<GeminiConfigNotSent>()
                    || acp_json_rpc_response_error(error)
                        .is_some_and(|rpc| matches!(rpc.code, Some(-32601 | -32602)))
            });
            if let Some(operation) = reservation {
                state
                    .settle_gemini_override_reservation(session_id, operation, external_id, undo)
                    .map_err(GeminiPromptDeferred::from_persistence)?;
            }
            if let Err(error) = reply {
                if matches!(
                    error.downcast_ref::<AcpResponseError>(),
                    Some(AcpResponseError::GeminiPersistence(_))
                ) {
                    return Err(error);
                }
                if protect_override && undo {
                    let mut cache = runtime.lock().expect("ACP runtime state mutex poisoned");
                    if cache.current_session_id.as_deref() == Some(external_id) {
                        cache.gemini_model_override_applied = false;
                    }
                }
                let mut cache = runtime.lock().expect("ACP runtime state mutex poisoned");
                if !apply_effort || provider_default {
                    publish_alternatives(&mut cache)?;
                }
                if resetting_override && acp_json_rpc_response_error(&error).is_some() {
                    return Err(error.context(GeminiPromptDeferred::ModelResetUnsettled));
                }
                return Err(error);
            }
            if !provider_default {
                let mut cache = runtime.lock().expect("ACP runtime state mutex poisoned");
                if cache.current_session_id.as_deref() != Some(external_id) {
                    return Err(GeminiPromptDeferred::ConfigChanged.into());
                }
                cache.gemini_model_override_applied = true;
                drop(cache);
                if let Some(token) = token {
                    let timeout = match refresh_budget {
                        Some(budget) => budget.remaining()?.min(SQLITE_BUSY_TIMEOUT),
                        None => SQLITE_BUSY_TIMEOUT,
                    };
                    state
                        .save_gemini_conversation(
                            session_id,
                            token,
                            external_id,
                            true,
                            None,
                            None,
                            timeout,
                        )
                        .map_err(GeminiPromptDeferred::from_persistence)?;
                }
            }
            model_set_to = Some(value.clone());
            continue;
        }
        if apply_effort
            && provider_default
            && matches!(cache.gemini_default_reset, GeminiDefaultReset::Restoring(_))
            && current_model.is_none()
            && let Some(discovery) = discovery_open
        {
            drop(cache);
            if !discovery.wait()? {
                discovery_open = None;
            }
            continue;
        }
        if resetting_override
            || (provider_default
                && matches!(
                    cache.gemini_default_reset,
                    GeminiDefaultReset::Unconfirmed { .. }
                        | GeminiDefaultReset::Restoring(_)
                        | GeminiDefaultReset::ReplyObserved(_)
                )
                && config
                    .is_none_or(|config| !cache.gemini_default_observation_settled(config, model)))
        {
            publish_alternatives(&mut cache)?;
            return Err(GeminiPromptDeferred::ModelResetUnsettled.into());
        }
        let effort_scoped = current_model.is_some()
            || config.is_some_and(|config| !gemini_has_model_selector(config));
        if apply_effort
            && let Some(discovery) = discovery_open
            && !(effort_scoped && config.is_some_and(gemini_has_effort_catalog))
            && !cache.gemini_model_only_discovery_complete
            && state
                .gemini_requested_effort(session_id, token)
                .is_some_and(|(requested, inherited)| {
                    requested.is_some()
                        || inherited.is_some_and(|effort| effort != GEMINI_PROVIDER_DEFAULT_EFFORT)
                })
        {
            let settled_model = current_model.is_some()
                || (provider_default && !config.is_some_and(gemini_has_model_selector));
            let generation = cache.gemini_config_generation;
            drop(cache);
            if !discovery.wait()? {
                discovery_open = None;
                let mut cache = runtime.lock().expect("ACP runtime state mutex poisoned");
                if settled_model
                    && cache.gemini_config_generation == generation
                    && cache.current_session_id.as_deref() == Some(external_id)
                {
                    cache.gemini_model_only_discovery_complete = true;
                }
            }
            continue;
        }
        if provider_default
            && config.is_some_and(gemini_has_model_selector)
            && current_model.is_none()
        {
            publish_alternatives(&mut cache)?;
            return Err(GeminiPromptDeferred::ModelResetUnsettled.into());
        }
        let Some(config) = config else {
            return Ok(cache.gemini_config_generation);
        };

        if apply_effort
            && effort_scoped
            && let Some(id) = gemini_effort_config_id(config)
            && let Some((requested, inherited)) = state.gemini_requested_effort(session_id, token)
        {
            let (current, options) = gemini_effort_observation(config);
            let find_effort = |value: &str| {
                options.iter().find(|option| {
                    option.value == value && !cache.gemini_rejected_efforts.contains(value)
                })
            };
            let selected = if requested.as_deref() == Some(GEMINI_PROVIDER_DEFAULT_EFFORT) {
                find_effort(GEMINI_PROVIDER_DEFAULT_EFFORT).or_else(|| find_effort("default"))
            } else {
                [requested.as_deref(), inherited.as_deref()]
                    .into_iter()
                    .flatten()
                    .find_map(find_effort)
            };
            if let Some(selected) =
                selected.filter(|option| Some(&option.value) != current.as_ref())
            {
                if sent == MAX_SETTERS {
                    break;
                }
                sent += 1;
                let id = id.to_owned();
                if token.is_some_and(|token| !state.gemini_setter_is_current(session_id, token)) {
                    return Err(GeminiPromptDeferred::ConfigChanged.into());
                }
                cache.gemini_pending_effort = Some(GeminiEffortSetter {
                    model: current_model.clone(),
                    selector: id.clone(),
                    value: selected.value.clone(),
                });
                drop(cache);
                let result = set_gemini_acp_config(writer, pending, external_id, &id, &selected.value, None)
                    .and_then(|reply| {
                        if gemini_current_model(&reply) != current_model
                            || gemini_effort_observation(&reply).0.as_ref() != Some(&selected.value)
                        {
                            bail!("Gemini did not acknowledge the selected reasoning effort for this model");
                        }
                        Ok(())
                    });
                let mut cache = runtime.lock().expect("ACP runtime state mutex poisoned");
                cache.gemini_pending_effort = None;
                if let Err(error) = result {
                    if matches!(
                        error.downcast_ref::<AcpResponseError>(),
                        Some(AcpResponseError::GeminiPersistence(_))
                    ) || cache.current_session_id.as_deref() != Some(external_id)
                        || token.is_some_and(|token| {
                            !state.session_matches_runtime_token(session_id, token)
                        })
                    {
                        return Err(error);
                    }
                    if let Some(config) = &cache.gemini_config {
                        let same_model = gemini_current_model(config) == current_model;
                        if matches!(
                            error.downcast_ref::<AcpResponseError>(),
                            Some(AcpResponseError::GeminiUnsupportedEffort(_))
                        ) {
                            continue;
                        }
                        state.observe_gemini_acp_config(
                            session_id,
                            token,
                            Some(model),
                            config,
                            same_model,
                            &cache,
                        )?;
                    }
                    return Err(error);
                }
                // The reader has already applied the reply. Read again in case a
                // later config notification superseded the confirmed selection.
                continue;
            }
        }

        publish_gemini_refresh(refresh_budget, || {
            state.observe_gemini_acp_config(
                session_id,
                token,
                Some(model),
                config,
                effort_scoped,
                &cache,
            )
        })?;
        if !apply_effort {
            // Release reader publication in the same critical section as the
            // terminal snapshot, so a newer live observation cannot disappear
            // between publishing and returning from the command.
            cache.gemini_refresh_active = false;
        }
        return Ok(cache.gemini_config_generation);
    }
    bail!("Gemini config changed repeatedly while preparing the session")
}

fn publish_gemini_refresh(
    budget: Option<&GeminiRefreshBudget>,
    publish: impl FnOnce() -> Result<()>,
) -> Result<()> {
    match budget {
        Some(budget) => budget.publish(publish),
        None => publish(),
    }
}

fn set_gemini_acp_config(
    writer: &mut impl Write,
    pending: &AcpPendingRequestMap,
    external_id: &str,
    id: &str,
    value: &str,
    budget: Option<&GeminiRefreshBudget>,
) -> Result<Value> {
    send_acp_config_request(
        writer,
        pending,
        "session/set_config_option",
        json!({"sessionId": external_id, "configId": id, "value": value}),
        Duration::from_secs(15),
        AcpAgent::Gemini,
        budget,
    )
}

pub(crate) fn gemini_refresh_matches(
    record: &SessionRecord,
    token: &RuntimeToken,
    model: &str,
) -> bool {
    record.session.agent == Agent::Gemini
        && record.runtime.matches_runtime_token(token)
        && matches!(
            record.session.status,
            SessionStatus::Idle | SessionStatus::Error
        )
        && !record.runtime_stop_in_progress
        && !record.runtime_reset_required
        && record.session.model == model
}

impl AppState {
    pub(crate) fn observe_gemini_conversation_model(
        &self,
        session_id: &str,
        token: &RuntimeToken,
        external_id: &str,
        models: &GeminiObservedModels,
    ) -> Result<Option<GeminiConversationState>> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return Ok(None);
        };
        let record = &mut inner.sessions[index];
        if record.session.agent != Agent::Gemini || !record.runtime.matches_runtime_token(token) {
            return Ok(None);
        }
        let Some(row) = record.gemini_conversation_for(external_id) else {
            return Ok(None);
        };
        let Some(proof) = row.confirmed_reset.as_ref() else {
            return Ok(Some(row.clone()));
        };
        if matches!(models, GeminiObservedModels::None)
            || matches!(models, GeminiObservedModels::One(model) if model == &proof.resolved_model)
        {
            return Ok(Some(row.clone()));
        }

        // A scoped contradictory catalog revokes the saved proof. An older
        // known-unsent reservation must not undo this independent protection.
        let mut revoked = row.clone();
        revoked.confirmed_reset = None;
        revoked.model_override_applied = true;
        record.gemini_conversation = Some(revoked.clone());
        record.gemini_override_reservation = None;
        record.mark_gemini_conversation_dirty();
        inner.stamp_session_at_index(index);
        self.persist_session_internal_locked(&inner, session_id)?;
        Ok(Some(revoked))
    }

    fn gemini_setter_is_current(&self, session_id: &str, token: &RuntimeToken) -> bool {
        let inner = self.inner.lock().expect("state mutex poisoned");
        inner.find_session_index(session_id).is_some_and(|index| {
            let record = &inner.sessions[index];
            !record.runtime_stop_in_progress && record.runtime.matches_runtime_token(token)
        })
    }

    pub(crate) fn gemini_refresh_is_current(
        &self,
        session_id: &str,
        token: &RuntimeToken,
        model: &str,
    ) -> bool {
        let inner = self.inner.lock().expect("state mutex poisoned");
        inner
            .find_session_index(session_id)
            .is_some_and(|index| gemini_refresh_matches(&inner.sessions[index], token, model))
    }

    pub(crate) fn gemini_requested_effort(
        &self,
        session_id: &str,
        token: Option<&RuntimeToken>,
    ) -> Option<(Option<String>, Option<String>)> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let record = &inner.sessions[inner.find_session_index(session_id)?];
        if token.is_some_and(|token| !record.runtime.matches_runtime_token(token)) {
            return None;
        }
        let reasoning = &record.session.gemini_reasoning;
        Some((reasoning.requested.clone(), reasoning.inherited.clone()))
    }

    pub(crate) fn observe_gemini_acp_config(
        &self,
        session_id: &str,
        token: Option<&RuntimeToken>,
        expected_model: Option<&str>,
        config: &Value,
        use_effort: bool,
        runtime: &AcpRuntimeState,
    ) -> Result<()> {
        let current_model = gemini_current_model(config);
        let has_model_choices = has_acp_config_option_list(config, "model");
        let models = acp_model_options(config, AcpAgent::Gemini);
        let (mut effort, mut choices) = if use_effort {
            gemini_effort_observation(config)
        } else {
            (None, Vec::new())
        };
        choices.retain(|choice| !runtime.gemini_rejected_efforts.contains(&choice.value));
        effort = effort.filter(|effort| !runtime.gemini_rejected_efforts.contains(effort));
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner.find_session_index(session_id);
        if runtime.gemini_refresh_active
            && let (Some(token), Some(model)) = (token, expected_model)
            && !index
                .is_some_and(|index| gemini_refresh_matches(&inner.sessions[index], token, model))
        {
            return Err(GeminiConfigRefreshDeferred.into());
        }
        let Some(index) = index else {
            return Ok(());
        };
        let record = &inner.sessions[index];
        if record.session.agent != Agent::Gemini
            || token.is_some_and(|token| !record.runtime.matches_runtime_token(token))
            || expected_model.is_some_and(|model| model != record.session.model)
        {
            return Ok(());
        }
        let effort_matches = use_effort
            && if gemini_model_is_provider_default(&record.session.model) {
                runtime.gemini_default_observation_settled(config, &record.session.model)
                    && (current_model.is_some() || !gemini_has_model_selector(config))
            } else {
                expected_model.is_some()
                    || current_model.as_deref() == Some(record.session.model.as_str())
            };
        let catalog_observed = effort_matches && gemini_has_effort_catalog(config);
        let model = current_model.filter(|_| {
            use_effort
                && expected_model.is_some_and(|model| !gemini_model_is_provider_default(model))
        });
        let (effort, choices) = if effort_matches {
            (effort, choices)
        } else {
            (None, Vec::new())
        };
        let session = &record.session;
        if model.as_ref().is_none_or(|model| model == &session.model)
            && (!has_model_choices || models == session.model_options)
            && effort == session.gemini_reasoning.current
            && choices == session.gemini_reasoning.options
            && catalog_observed == session.gemini_reasoning.catalog_observed
        {
            return Ok(());
        }
        let record = inner
            .session_mut_by_index(index)
            .expect("valid Gemini session index");
        if let Some(model) = model {
            record.session.model = model;
        }
        if has_model_choices {
            record.session.model_options = models;
        }
        record.session.gemini_reasoning.current = effort;
        record.session.gemini_reasoning.options = choices;
        record.session.gemini_reasoning.catalog_observed = catalog_observed;
        self.commit_gemini_snapshot_locked(&mut inner)?;
        Ok(())
    }

    pub(crate) fn commit_gemini_snapshot_locked(
        &self,
        inner: &mut StateInner,
    ) -> Result<PersistDispatchOutcome> {
        let previous_revision = inner.revision;
        let committed = self.commit_persisted_delta_locked_with_outcome(inner);
        // Clients must see every allocated revision, including a visible change
        // whose synchronous save failed. The writer still needs the save result.
        if inner.revision != previous_revision {
            self.publish_state_locked(inner);
        }
        committed.map(|(_, outcome)| outcome)
    }
}
