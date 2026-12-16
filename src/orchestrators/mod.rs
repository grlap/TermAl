/*
Orchestrator templates and runtime instances.

Two persistence surfaces + one lifecycle state machine:

- Templates live in `~/.termal/orchestrators.json` (an
  `OrchestratorTemplateStore`) and describe a graph of session
  templates connected by transitions. Creation, update, and delete
  go through the `list/get/create/update/delete_orchestrator_template`
  CRUD impl on `AppState`; drafts normalize through
  `normalize_orchestrator_template_draft` before persist so bad
  position data or orphan transitions are rejected at the API
  boundary.
- Instances live inside `StateInner.orchestrator_instances` and
  travel with the ordinary session state (same commit_locked + SSE
  broadcast + SQLite delta persist). An instance is created from a
  template at a specific revision; once launched, the template can
  evolve without affecting running instances.

Lifecycle per instance:

  create_orchestrator_instance
    -> create backing sessions from the template's starting node
    -> mark instance `running`
    -> publish_orchestrators_updated (SSE fan-out)
    [session completion arrives]
    -> accept_next_pending_orchestrator_transition
    -> transitions::evaluate_*_transition
       -> dispatch downstream prompts on a new / existing session
    [user pause]
    -> pause_orchestrator_instance freezes auto-dispatch but keeps
       children alive
    [user resume]
    -> resume_orchestrator_instance re-fires pending transitions
    [user stop]
    -> begin_orchestrator_stop + session kills
    -> note_stopped_orchestrator_session tracks children
    -> finish_orchestrator_stop flips the instance to `stopped`

Boundary between files:

- `mod.rs` (this file) — template CRUD, instance creation, and the
  normalizers that validate drafts.
- `lifecycle.rs` — the running-instance state machine
  (pause/resume/stop + pending-transition drain + stopping-session
  snapshot helpers).
- `transitions.rs` — the per-transition engine that
  decides what a transition does (prompt injection, model switch,
  branching) based on the template's declaration.

Persistence semantics: the template store is rewritten on every
CRUD mutation via `persist_orchestrator_template_store`. Instance
mutations flow through `session_mut_by_index`-adjacent calls on
`StateInner` so they land in the SQLite delta persist alongside the
affected sessions.
*/

pub(crate) mod lifecycle;
pub(crate) mod transitions;

use crate::api::run_blocking_api;
use crate::codex::resolve_termal_data_dir;
use crate::opencode::normalize_opencode_model;
use crate::orchestrators::transitions::{
    apply_orchestrator_template_session_settings, referenced_sessions_for_orchestrators,
    update_orchestrator_delivery_cursor,
};
use crate::output::encoding::Json;
use crate::session::{QueuedPromptSource, clear_stopped_orchestrator_queued_prompts};
use crate::state::{AppState, StateInner};
use crate::turns::LOCAL_REMOTE_ID;
use crate::wire::{Agent, ApiError, DeltaEvent, StateResponse};
use anyhow::{Context, Result};
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::path::{Path as FsPath, PathBuf};
use uuid::Uuid;

/// Resolves orchestrator templates path.
pub(crate) fn resolve_orchestrator_templates_path(default_workdir: &str) -> PathBuf {
    resolve_termal_data_dir(default_workdir).join("orchestrators.json")
}

/// Loads orchestrator template store.
fn load_orchestrator_template_store(path: &FsPath) -> Result<OrchestratorTemplateStore> {
    if !path.exists() {
        return Ok(OrchestratorTemplateStore::default());
    }

    let raw = fs::read(path).with_context(|| format!("failed to read `{}`", path.display()))?;
    let encoded: Value = serde_json::from_slice(&raw)
        .with_context(|| format!("failed to parse `{}`", path.display()))?;
    let mut store: OrchestratorTemplateStore =
        serde_json::from_value(encoded).with_context(|| {
            format!(
                "failed to deserialize orchestrator templates from `{}`",
                path.display()
            )
        })?;
    store.normalize();
    Ok(store)
}

/// Persists orchestrator template store.
fn persist_orchestrator_template_store(
    path: &FsPath,
    store: &OrchestratorTemplateStore,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create `{}`", parent.display()))?;
    }

    let encoded =
        serde_json::to_vec_pretty(store).context("failed to serialize orchestrator templates")?;
    fs::write(path, encoded).with_context(|| format!("failed to write `{}`", path.display()))
}

/// Stamps orchestrator template now.
pub(crate) fn stamp_orchestrator_template_now() -> String {
    Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// Returns the default next orchestrator template number.
fn default_next_orchestrator_template_number() -> usize {
    1
}

/// Returns whether false.
pub(crate) fn is_false(value: &bool) -> bool {
    !*value
}

const MAX_ORCHESTRATOR_TEMPLATE_SESSIONS: usize = 50;
const MAX_ORCHESTRATOR_TEMPLATE_TRANSITIONS: usize = 200;

/// Stores orchestrator template.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct OrchestratorTemplateStore {
    #[serde(default = "default_next_orchestrator_template_number")]
    next_template_number: usize,
    #[serde(default)]
    templates: Vec<OrchestratorTemplate>,
}

impl Default for OrchestratorTemplateStore {
    /// Builds the default value.
    fn default() -> Self {
        Self {
            next_template_number: default_next_orchestrator_template_number(),
            templates: Vec::new(),
        }
    }
}

impl OrchestratorTemplateStore {
    /// Ensures `next_template_number` is greater than every existing
    /// template's number, even if the on-disk file was edited out of
    /// band. Prevents a name collision if a user hand-edits
    /// `orchestrators.json` to insert a template with a high number.
    fn normalize(&mut self) {
        let max_number = self
            .templates
            .iter()
            .filter_map(|template| {
                template
                    .id
                    .strip_prefix("orchestrator-template-")
                    .and_then(|value| value.parse::<usize>().ok())
            })
            .max()
            .unwrap_or(0);

        self.next_template_number = self
            .next_template_number
            .max(max_number.saturating_add(1))
            .max(1);
    }
}

/// Defines the orchestrator transition trigger variants.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum OrchestratorTransitionTrigger {
    #[default]
    OnCompletion,
}

/// Enumerates orchestrator transition result modes.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum OrchestratorTransitionResultMode {
    None,
    LastResponse,
    Summary,
    SummaryAndLastResponse,
}

/// Enumerates orchestrator session input modes.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum OrchestratorSessionInputMode {
    #[default]
    Queue,
    Consolidate,
}

/// Represents orchestrator node position.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OrchestratorNodePosition {
    pub(crate) x: f64,
    pub(crate) y: f64,
}

/// Represents the orchestrator session template.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OrchestratorSessionTemplate {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) agent: Agent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
    #[serde(default)]
    pub(crate) instructions: String,
    #[serde(default)]
    pub(crate) auto_approve: bool,
    pub(crate) input_mode: OrchestratorSessionInputMode,
    pub(crate) position: OrchestratorNodePosition,
}

/// Represents orchestrator template transition.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OrchestratorTemplateTransition {
    pub(crate) id: String,
    pub(crate) from_session_id: String,
    pub(crate) to_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) from_anchor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) to_anchor: Option<String>,
    #[serde(default)]
    pub(crate) trigger: OrchestratorTransitionTrigger,
    pub(crate) result_mode: OrchestratorTransitionResultMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) prompt_template: Option<String>,
}

/// Represents orchestrator template draft.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OrchestratorTemplateDraft {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) project_id: Option<String>,
    #[serde(default)]
    pub(crate) sessions: Vec<OrchestratorSessionTemplate>,
    #[serde(default)]
    pub(crate) transitions: Vec<OrchestratorTemplateTransition>,
}

/// Represents the orchestrator template.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OrchestratorTemplate {
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) project_id: Option<String>,
    #[serde(default)]
    pub(crate) sessions: Vec<OrchestratorSessionTemplate>,
    #[serde(default)]
    pub(crate) transitions: Vec<OrchestratorTemplateTransition>,
    pub(crate) created_at: String,
    pub(crate) updated_at: String,
}

/// Represents the orchestrator templates response payload.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OrchestratorTemplatesResponse {
    pub(crate) templates: Vec<OrchestratorTemplate>,
}

/// Represents the orchestrator template response payload.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OrchestratorTemplateResponse {
    pub(crate) template: OrchestratorTemplate,
}

impl AppState {
    /// Lists orchestrator templates.
    pub(crate) fn list_orchestrator_templates(
        &self,
    ) -> Result<OrchestratorTemplatesResponse, ApiError> {
        let _guard = self
            .orchestrator_templates_lock
            .lock()
            .expect("orchestrator templates mutex poisoned");
        let store = load_orchestrator_template_store(self.orchestrator_templates_path.as_path())
            .map_err(|err| {
                ApiError::internal(format!("failed to load orchestrator templates: {err:#}"))
            })?;
        Ok(OrchestratorTemplatesResponse {
            templates: store.templates,
        })
    }

    /// Gets orchestrator template.
    pub(crate) fn get_orchestrator_template(
        &self,
        template_id: &str,
    ) -> Result<OrchestratorTemplateResponse, ApiError> {
        let _guard = self
            .orchestrator_templates_lock
            .lock()
            .expect("orchestrator templates mutex poisoned");
        let store = load_orchestrator_template_store(self.orchestrator_templates_path.as_path())
            .map_err(|err| {
                ApiError::internal(format!("failed to load orchestrator templates: {err:#}"))
            })?;
        let template = store
            .templates
            .into_iter()
            .find(|template| template.id == template_id)
            .ok_or_else(|| ApiError::not_found("orchestrator template not found"))?;
        Ok(OrchestratorTemplateResponse { template })
    }

    /// Creates orchestrator template.
    pub(crate) fn create_orchestrator_template(
        &self,
        request: OrchestratorTemplateDraft,
    ) -> Result<OrchestratorTemplateResponse, ApiError> {
        let normalized = normalize_orchestrator_template_draft(request)?;
        let _guard = self
            .orchestrator_templates_lock
            .lock()
            .expect("orchestrator templates mutex poisoned");
        let mut store =
            load_orchestrator_template_store(self.orchestrator_templates_path.as_path()).map_err(
                |err| ApiError::internal(format!("failed to load orchestrator templates: {err:#}")),
            )?;
        let id = format!("orchestrator-template-{}", store.next_template_number);
        store.next_template_number = store.next_template_number.saturating_add(1).max(1);
        let now = stamp_orchestrator_template_now();
        let template = OrchestratorTemplate {
            id,
            name: normalized.name,
            description: normalized.description,
            project_id: normalized.project_id,
            sessions: normalized.sessions,
            transitions: normalized.transitions,
            created_at: now.clone(),
            updated_at: now,
        };
        store.templates.push(template.clone());
        persist_orchestrator_template_store(self.orchestrator_templates_path.as_path(), &store)
            .map_err(|err| {
                ApiError::internal(format!("failed to persist orchestrator templates: {err:#}"))
            })?;
        Ok(OrchestratorTemplateResponse { template })
    }

    /// Updates orchestrator template.
    pub(crate) fn update_orchestrator_template(
        &self,
        template_id: &str,
        request: OrchestratorTemplateDraft,
    ) -> Result<OrchestratorTemplateResponse, ApiError> {
        let normalized = normalize_orchestrator_template_draft(request)?;
        let _guard = self
            .orchestrator_templates_lock
            .lock()
            .expect("orchestrator templates mutex poisoned");
        let mut store =
            load_orchestrator_template_store(self.orchestrator_templates_path.as_path()).map_err(
                |err| ApiError::internal(format!("failed to load orchestrator templates: {err:#}")),
            )?;
        let index = store
            .templates
            .iter()
            .position(|template| template.id == template_id)
            .ok_or_else(|| ApiError::not_found("orchestrator template not found"))?;
        let created_at = store.templates[index].created_at.clone();
        let template = OrchestratorTemplate {
            id: template_id.to_owned(),
            name: normalized.name,
            description: normalized.description,
            project_id: normalized.project_id,
            sessions: normalized.sessions,
            transitions: normalized.transitions,
            created_at,
            updated_at: stamp_orchestrator_template_now(),
        };
        store.templates[index] = template.clone();
        persist_orchestrator_template_store(self.orchestrator_templates_path.as_path(), &store)
            .map_err(|err| {
                ApiError::internal(format!("failed to persist orchestrator templates: {err:#}"))
            })?;
        Ok(OrchestratorTemplateResponse { template })
    }

    /// Deletes orchestrator template.
    pub(crate) fn delete_orchestrator_template(
        &self,
        template_id: &str,
    ) -> Result<OrchestratorTemplatesResponse, ApiError> {
        let _guard = self
            .orchestrator_templates_lock
            .lock()
            .expect("orchestrator templates mutex poisoned");
        let mut store =
            load_orchestrator_template_store(self.orchestrator_templates_path.as_path()).map_err(
                |err| ApiError::internal(format!("failed to load orchestrator templates: {err:#}")),
            )?;
        let index = store
            .templates
            .iter()
            .position(|template| template.id == template_id)
            .ok_or_else(|| ApiError::not_found("orchestrator template not found"))?;
        store.templates.remove(index);
        persist_orchestrator_template_store(self.orchestrator_templates_path.as_path(), &store)
            .map_err(|err| {
                ApiError::internal(format!("failed to persist orchestrator templates: {err:#}"))
            })?;
        Ok(OrchestratorTemplatesResponse {
            templates: store.templates,
        })
    }
}

/// Lists orchestrator templates.
pub(crate) async fn list_orchestrator_templates(
    State(state): State<AppState>,
) -> Result<Json<OrchestratorTemplatesResponse>, ApiError> {
    let response = run_blocking_api(move || state.list_orchestrator_templates()).await?;
    Ok(Json(response))
}

/// Gets orchestrator template.
pub(crate) async fn get_orchestrator_template(
    State(state): State<AppState>,
    AxumPath(template_id): AxumPath<String>,
) -> Result<Json<OrchestratorTemplateResponse>, ApiError> {
    let response = run_blocking_api(move || state.get_orchestrator_template(&template_id)).await?;
    Ok(Json(response))
}

/// Creates orchestrator template.
pub(crate) async fn create_orchestrator_template(
    State(state): State<AppState>,
    Json(request): Json<OrchestratorTemplateDraft>,
) -> Result<(StatusCode, Json<OrchestratorTemplateResponse>), ApiError> {
    let response = run_blocking_api(move || state.create_orchestrator_template(request)).await?;
    Ok((StatusCode::CREATED, Json(response)))
}

/// Updates orchestrator template.
pub(crate) async fn update_orchestrator_template(
    State(state): State<AppState>,
    AxumPath(template_id): AxumPath<String>,
    Json(request): Json<OrchestratorTemplateDraft>,
) -> Result<Json<OrchestratorTemplateResponse>, ApiError> {
    let response =
        run_blocking_api(move || state.update_orchestrator_template(&template_id, request)).await?;
    Ok(Json(response))
}

/// Deletes orchestrator template.
pub(crate) async fn delete_orchestrator_template(
    State(state): State<AppState>,
    AxumPath(template_id): AxumPath<String>,
) -> Result<Json<OrchestratorTemplatesResponse>, ApiError> {
    let response =
        run_blocking_api(move || state.delete_orchestrator_template(&template_id)).await?;
    Ok(Json(response))
}

/// Normalizes orchestrator template draft.
fn normalize_orchestrator_template_draft(
    draft: OrchestratorTemplateDraft,
) -> Result<OrchestratorTemplateDraft, ApiError> {
    let name = normalize_required_orchestrator_text(&draft.name, "template name")?;
    let description = draft.description.trim().to_owned();
    let session_count = draft.sessions.len();
    let transition_count = draft.transitions.len();

    if session_count > MAX_ORCHESTRATOR_TEMPLATE_SESSIONS {
        return Err(ApiError::bad_request(format!(
            "orchestrator templates support at most {MAX_ORCHESTRATOR_TEMPLATE_SESSIONS} sessions"
        )));
    }
    if transition_count > MAX_ORCHESTRATOR_TEMPLATE_TRANSITIONS {
        return Err(ApiError::bad_request(format!(
            "orchestrator templates support at most {MAX_ORCHESTRATOR_TEMPLATE_TRANSITIONS} transitions"
        )));
    }

    let mut session_ids = HashSet::new();
    let mut sessions = Vec::with_capacity(session_count);
    for session in draft.sessions {
        let normalized = normalize_orchestrator_session_template(session)?;
        if !session_ids.insert(normalized.id.clone()) {
            return Err(ApiError::bad_request(format!(
                "duplicate session id `{}`",
                normalized.id
            )));
        }
        sessions.push(normalized);
    }

    if sessions.is_empty() {
        return Err(ApiError::bad_request(
            "an orchestrator template needs at least one session",
        ));
    }

    let valid_node_ids = sessions
        .iter()
        .map(|session| session.id.clone())
        .collect::<HashSet<_>>();

    let mut transition_ids = HashSet::new();
    let mut transitions = Vec::with_capacity(transition_count);
    for transition in draft.transitions {
        let normalized = normalize_orchestrator_transition(transition)?;
        if !transition_ids.insert(normalized.id.clone()) {
            return Err(ApiError::bad_request(format!(
                "duplicate transition id `{}`",
                normalized.id
            )));
        }
        if !valid_node_ids.contains(&normalized.from_session_id) {
            return Err(ApiError::bad_request(format!(
                "transition `{}` references unknown source `{}`",
                normalized.id, normalized.from_session_id
            )));
        }
        if !valid_node_ids.contains(&normalized.to_session_id) {
            return Err(ApiError::bad_request(format!(
                "transition `{}` references unknown target `{}`",
                normalized.id, normalized.to_session_id
            )));
        }
        transitions.push(normalized);
    }

    let project_id = draft
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    Ok(OrchestratorTemplateDraft {
        name,
        description,
        project_id,
        sessions,
        transitions,
    })
}

/// Builds a runtime template from a draft payload.
pub(crate) fn orchestrator_template_from_draft(
    template_id: &str,
    draft: OrchestratorTemplateDraft,
) -> Result<OrchestratorTemplate, ApiError> {
    let normalized = normalize_orchestrator_template_draft(draft)?;
    let now = stamp_orchestrator_template_now();
    Ok(OrchestratorTemplate {
        id: template_id.to_owned(),
        name: normalized.name,
        description: normalized.description,
        project_id: normalized.project_id,
        sessions: normalized.sessions,
        transitions: normalized.transitions,
        created_at: now.clone(),
        updated_at: now,
    })
}

/// Converts a stored template into a launch payload.
pub(crate) fn orchestrator_template_to_draft(
    template: &OrchestratorTemplate,
) -> OrchestratorTemplateDraft {
    OrchestratorTemplateDraft {
        name: template.name.clone(),
        description: template.description.clone(),
        project_id: template.project_id.clone(),
        sessions: template.sessions.clone(),
        transitions: template.transitions.clone(),
    }
}

/// Normalizes orchestrator session template.
pub(crate) fn normalize_orchestrator_session_template(
    template: OrchestratorSessionTemplate,
) -> Result<OrchestratorSessionTemplate, ApiError> {
    let model = normalize_optional_orchestrator_text(template.model);
    let model = if template.agent.supports_opencode_settings() {
        model
            .as_deref()
            .map(normalize_opencode_model)
            .transpose()
            .map_err(|err| ApiError::bad_request(err.to_string()))?
    } else {
        model
    };
    Ok(OrchestratorSessionTemplate {
        id: normalize_required_orchestrator_text(&template.id, "session id")?,
        name: normalize_required_orchestrator_text(&template.name, "session name")?,
        agent: template.agent,
        model,
        instructions: template.instructions.trim().to_owned(),
        auto_approve: template.auto_approve,
        input_mode: template.input_mode,
        position: normalize_orchestrator_position(template.position)?,
    })
}

/// Normalizes orchestrator transition.
fn normalize_orchestrator_transition(
    transition: OrchestratorTemplateTransition,
) -> Result<OrchestratorTemplateTransition, ApiError> {
    Ok(OrchestratorTemplateTransition {
        id: normalize_required_orchestrator_text(&transition.id, "transition id")?,
        from_session_id: normalize_required_orchestrator_text(
            &transition.from_session_id,
            "transition source",
        )?,
        to_session_id: normalize_required_orchestrator_text(
            &transition.to_session_id,
            "transition target",
        )?,
        from_anchor: transition.from_anchor,
        to_anchor: transition.to_anchor,
        trigger: transition.trigger,
        result_mode: transition.result_mode,
        prompt_template: normalize_optional_orchestrator_text(transition.prompt_template),
    })
}

/// Normalizes required orchestrator text.
fn normalize_required_orchestrator_text(value: &str, label: &str) -> Result<String, ApiError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request(format!("{label} cannot be empty")));
    }
    Ok(trimmed.to_owned())
}

/// Normalizes optional orchestrator text.
fn normalize_optional_orchestrator_text(value: Option<String>) -> Option<String> {
    value.and_then(|entry| {
        let trimmed = entry.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

/// Normalizes orchestrator position.
fn normalize_orchestrator_position(
    position: OrchestratorNodePosition,
) -> Result<OrchestratorNodePosition, ApiError> {
    if !position.x.is_finite() || !position.y.is_finite() {
        return Err(ApiError::bad_request(
            "template canvas positions must be finite numbers",
        ));
    }

    Ok(position)
}

/// Enumerates orchestrator instance states.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum OrchestratorInstanceStatus {
    #[default]
    Running,
    Paused,
    Stopped,
}

/// Represents a orchestrator session instance.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OrchestratorSessionInstance {
    pub(crate) template_session_id: String,
    pub(crate) session_id: String,
    /// Highest completion revision observed for this runtime session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) last_completion_revision: Option<u64>,
    /// Highest completion revision whose transitions were fully acknowledged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) last_delivered_completion_revision: Option<u64>,
}

/// Represents pending transition.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PendingTransition {
    pub(crate) id: String,
    pub(crate) transition_id: String,
    pub(crate) source_session_id: String,
    pub(crate) destination_session_id: String,
    pub(crate) completion_revision: u64,
    pub(crate) rendered_prompt: String,
    pub(crate) created_at: String,
}

/// Represents consolidated pending transitions.
#[derive(Clone, Debug)]
pub(crate) struct ConsolidatedPendingTransitions {
    pub(crate) prompt_pendings: Vec<PendingTransition>,
    pub(crate) acknowledged_pendings: Vec<PendingTransition>,
}

/// Represents consolidated pending inspection.
#[derive(Clone, Debug)]
pub(crate) struct ConsolidatedPendingInspection {
    pub(crate) prompt_pendings: Vec<PendingTransition>,
    pub(crate) acknowledged_pendings: Vec<PendingTransition>,
    pub(crate) missing_source_session_ids: Vec<String>,
}

/// Enumerates pending transition actions.
#[derive(Clone, Debug)]
pub(crate) enum PendingTransitionAction {
    Acknowledge {
        instance_index: usize,
        pendings: Vec<PendingTransition>,
    },
    Deliver {
        destination_session_id: String,
        destination_template: Option<OrchestratorSessionTemplate>,
        instance_index: usize,
        pendings: Vec<PendingTransition>,
        rendered_prompt: String,
    },
}

/// Represents a orchestrator instance.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OrchestratorInstance {
    pub(crate) id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) remote_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) remote_orchestrator_id: Option<String>,
    pub(crate) template_id: String,
    #[serde(default)]
    pub(crate) project_id: String,
    pub(crate) template_snapshot: OrchestratorTemplate,
    #[serde(default)]
    pub(crate) status: OrchestratorInstanceStatus,
    #[serde(default)]
    pub(crate) session_instances: Vec<OrchestratorSessionInstance>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) pending_transitions: Vec<PendingTransition>,
    pub(crate) created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) error_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) completed_at: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) stop_in_progress: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) active_session_ids_during_stop: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) stopped_session_ids_during_stop: Vec<String>,
}

/// Represents the create orchestrator instance request payload.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateOrchestratorInstanceRequest {
    pub(crate) template_id: String,
    #[serde(default)]
    pub(crate) project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) template: Option<OrchestratorTemplateDraft>,
}

/// Represents the orchestrator instances response payload.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OrchestratorInstancesResponse {
    pub(crate) orchestrators: Vec<OrchestratorInstance>,
}

/// Represents the orchestrator instance response payload.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OrchestratorInstanceResponse {
    pub(crate) orchestrator: OrchestratorInstance,
}

/// Represents the create orchestrator instance response payload.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateOrchestratorInstanceResponse {
    pub(crate) orchestrator: OrchestratorInstance,
    pub(crate) state: StateResponse,
}

impl StateInner {
    /// Normalizes orchestrator instances.
    pub(crate) fn normalize_orchestrator_instances(&mut self) {
        let persisted_non_running_session_ids = HashSet::new();
        self.normalize_orchestrator_instances_with_persisted_non_running(
            &persisted_non_running_session_ids,
        );
    }

    /// Normalizes orchestrator instances with persisted non running.
    pub(crate) fn normalize_orchestrator_instances_with_persisted_non_running(
        &mut self,
        persisted_non_running_session_ids: &HashSet<String>,
    ) {
        let available_session_ids = self
            .sessions
            .iter()
            .map(|record| record.session.id.clone())
            .collect::<HashSet<_>>();

        self.orchestrator_instances
            .retain(|instance| !instance.id.trim().is_empty());

        let mut recovered_stop_in_progress_session_ids = HashSet::new();
        for instance in &mut self.orchestrator_instances {
            instance.template_id = instance.template_id.trim().to_owned();
            instance.project_id = instance.project_id.trim().to_owned();
            instance
                .session_instances
                .retain(|session| available_session_ids.contains(&session.session_id));
            instance.pending_transitions.retain(|transition| {
                available_session_ids.contains(&transition.source_session_id)
                    && available_session_ids.contains(&transition.destination_session_id)
            });
            if let Some(active_session_ids_during_stop) =
                instance.active_session_ids_during_stop.as_mut()
            {
                active_session_ids_during_stop
                    .retain(|session_id| available_session_ids.contains(session_id));
                active_session_ids_during_stop.sort();
                active_session_ids_during_stop.dedup();
            }
            instance
                .stopped_session_ids_during_stop
                .retain(|session_id| available_session_ids.contains(session_id));
            if instance.stop_in_progress {
                let recovered_stopped_session_ids = instance
                    .stopped_session_ids_during_stop
                    .iter()
                    .cloned()
                    .collect::<HashSet<_>>();
                let stop_reached_all_active_children = instance
                    .active_session_ids_during_stop
                    .as_ref()
                    .is_some_and(|active_session_ids| {
                        active_session_ids.iter().all(|session_id| {
                            recovered_stopped_session_ids.contains(session_id)
                                || persisted_non_running_session_ids.contains(session_id)
                        })
                    });
                if stop_reached_all_active_children {
                    instance.status = OrchestratorInstanceStatus::Stopped;
                    instance.pending_transitions.clear();
                    instance.error_message = None;
                    if instance.completed_at.is_none() {
                        instance.completed_at = Some(stamp_orchestrator_template_now());
                    }
                } else if !recovered_stopped_session_ids.is_empty() {
                    recovered_stop_in_progress_session_ids
                        .extend(recovered_stopped_session_ids.iter().cloned());
                    let dropped_pendings = instance
                        .pending_transitions
                        .iter()
                        .filter(|pending| {
                            recovered_stopped_session_ids.contains(&pending.destination_session_id)
                        })
                        .cloned()
                        .collect::<Vec<_>>();
                    for pending in &dropped_pendings {
                        instance
                            .pending_transitions
                            .retain(|candidate| candidate.id != pending.id);
                        update_orchestrator_delivery_cursor(
                            instance,
                            &pending.source_session_id,
                            pending.completion_revision,
                        );
                    }
                }
                instance.stop_in_progress = false;
                instance.active_session_ids_during_stop = None;
                instance.stopped_session_ids_during_stop.clear();
            }
            if instance.status == OrchestratorInstanceStatus::Stopped {
                instance.pending_transitions.clear();
                instance.active_session_ids_during_stop = None;
                instance.stopped_session_ids_during_stop.clear();
            }
        }

        self.orchestrator_instances
            .retain(|instance| !instance.session_instances.is_empty());

        let stopped_session_ids = self
            .orchestrator_instances
            .iter()
            .filter(|instance| instance.status == OrchestratorInstanceStatus::Stopped)
            .flat_map(|instance| {
                instance
                    .session_instances
                    .iter()
                    .map(|session| session.session_id.clone())
            })
            .chain(recovered_stop_in_progress_session_ids)
            .collect::<HashSet<_>>();
        for session_id in stopped_session_ids {
            let Some(session_index) = self.find_session_index(&session_id) else {
                continue;
            };
            // Check before stamped access: unchanged stopped children must
            // not replay their durable transcript tails on the first tick.
            if !self.sessions[session_index]
                .queued_prompts
                .iter()
                .any(|queued| queued.source == QueuedPromptSource::Orchestrator)
            {
                continue;
            }
            // Actual queue clears still need a fresh stamp so both boot and
            // delete-session callers persist the change through their delta.
            if let Some(record) = self.session_mut_by_index(session_index) {
                clear_stopped_orchestrator_queued_prompts(record);
            }
        }
    }
}

impl AppState {
    /// Lists orchestrator instances.
    pub(crate) fn list_orchestrator_instances(
        &self,
    ) -> Result<OrchestratorInstancesResponse, ApiError> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        Ok(OrchestratorInstancesResponse {
            orchestrators: inner.orchestrator_instances.clone(),
        })
    }

    /// Gets orchestrator instance.
    pub(crate) fn get_orchestrator_instance(
        &self,
        instance_id: &str,
    ) -> Result<OrchestratorInstanceResponse, ApiError> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let orchestrator = inner
            .orchestrator_instances
            .iter()
            .find(|instance| instance.id == instance_id)
            .cloned()
            .ok_or_else(|| ApiError::not_found("orchestrator instance not found"))?;
        Ok(OrchestratorInstanceResponse { orchestrator })
    }

    /// Publishes orchestrators updated.
    pub(crate) fn publish_orchestrators_updated(
        &self,
        inner: &StateInner,
        revision: u64,
        orchestrators: Vec<OrchestratorInstance>,
    ) {
        let sessions =
            referenced_sessions_for_orchestrators(&self.server_instance_id, inner, &orchestrators);
        self.publish_delta_locked(
            &inner,
            DeltaEvent::OrchestratorsUpdated {
                revision,
                orchestrators,
                sessions,
            },
        );
    }

    /// Publishes orchestrators updated solely to local UI subscribers (used
    /// after applying an inbound remote `OrchestratorsUpdated` delta so peer
    /// updates never echo back to `nativeOnly=1` streams).
    pub(crate) fn publish_local_ui_orchestrators_updated(
        &self,
        inner: &StateInner,
        revision: u64,
        orchestrators: Vec<OrchestratorInstance>,
    ) {
        let sessions =
            referenced_sessions_for_orchestrators(&self.server_instance_id, inner, &orchestrators);
        self.publish_local_ui_delta_locked(
            &inner,
            DeltaEvent::OrchestratorsUpdated {
                revision,
                orchestrators,
                sessions,
            },
        );
    }

    /// Creates orchestrator instance.
    pub(crate) fn create_orchestrator_instance(
        &self,
        request: CreateOrchestratorInstanceRequest,
    ) -> Result<CreateOrchestratorInstanceResponse, ApiError> {
        self.create_orchestrator_instance_with_agent_setup_validator(request, |agent, workdir| {
            self.validate_agent_session_setup_for_state(agent, workdir)
        })
    }

    /// Creates an orchestrator with an injectable unlocked readiness preflight.
    ///
    /// Keeping the interleaving point explicit lets lifecycle tests mutate the
    /// project while validation is in flight without adding test-only behavior
    /// to the production readiness resolver.
    pub(crate) fn create_orchestrator_instance_with_agent_setup_validator(
        &self,
        request: CreateOrchestratorInstanceRequest,
        mut validate_agent_session_setup: impl FnMut(Agent, &str) -> Result<(), String>,
    ) -> Result<CreateOrchestratorInstanceResponse, ApiError> {
        let template_id =
            normalize_required_orchestrator_text(&request.template_id, "template id")?;

        let template = if let Some(inline_template) = request.template.clone() {
            orchestrator_template_from_draft(&template_id, inline_template)?
        } else {
            let _guard = self
                .orchestrator_templates_lock
                .lock()
                .expect("orchestrator templates mutex poisoned");
            let store =
                load_orchestrator_template_store(self.orchestrator_templates_path.as_path())
                    .map_err(|err| {
                        ApiError::internal(format!(
                            "failed to load orchestrator templates: {err:#}"
                        ))
                    })?;
            store
                .templates
                .into_iter()
                .find(|template| template.id == template_id)
                .ok_or_else(|| ApiError::not_found("orchestrator template not found"))?
        };
        let project_id = request
            .project_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(template.project_id.as_deref())
            .ok_or_else(|| {
                ApiError::bad_request(
                    "no project specified; set a project on the template or provide one in the request",
                )
            })?;
        let project = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .find_project(project_id)
                .cloned()
                .ok_or_else(|| ApiError::not_found(format!("unknown project `{project_id}`")))?
        };
        if project.remote_id != LOCAL_REMOTE_ID {
            return self.create_remote_orchestrator_proxy(&template, &project);
        }

        // Readiness resolution may probe PATH and the filesystem. Validate
        // every distinct agent before entering the state mutation critical
        // section so a failure cannot leave a partially created instance.
        let mut validated_agents = Vec::new();
        for template_session in &template.sessions {
            if validated_agents.contains(&template_session.agent) {
                continue;
            }
            validate_agent_session_setup(template_session.agent, &project.root_path)
                .map_err(ApiError::bad_request)?;
            validated_agents.push(template_session.agent);
        }
        let preflight_project_root = project.root_path.clone();

        let (state, orchestrator) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            // Project deletion uses this same mutex for its detach sweep. A
            // second lookup here makes creation serialize on either side of
            // that sweep instead of reviving the stale preflight snapshot.
            let project = inner
                .find_project(project_id)
                .cloned()
                .ok_or_else(|| ApiError::not_found(format!("unknown project `{project_id}`")))?;
            if project.remote_id != LOCAL_REMOTE_ID || project.root_path != preflight_project_root {
                return Err(ApiError::conflict(
                    "project changed while creating the orchestrator",
                ));
            }
            let mut session_instances = Vec::with_capacity(template.sessions.len());
            for template_session in &template.sessions {
                let record = inner.create_session(
                    template_session.agent,
                    Some(template_session.name.clone()),
                    project.root_path.clone(),
                    Some(project.id.clone()),
                    template_session.model.clone(),
                );
                let index = inner
                    .find_session_index(&record.session.id)
                    .ok_or_else(|| ApiError::internal("new session disappeared during creation"))?;
                apply_orchestrator_template_session_settings(
                    inner
                        .session_mut_by_index(index)
                        .expect("session index should be valid"),
                    template_session,
                );
                session_instances.push(OrchestratorSessionInstance {
                    template_session_id: template_session.id.clone(),
                    session_id: record.session.id.clone(),
                    last_completion_revision: None,
                    last_delivered_completion_revision: None,
                });
            }

            let orchestrator = OrchestratorInstance {
                id: format!("orchestrator-instance-{}", Uuid::new_v4()),
                remote_id: None,
                remote_orchestrator_id: None,
                template_id: template.id.clone(),
                project_id: project.id.clone(),
                template_snapshot: template,
                status: OrchestratorInstanceStatus::Running,
                session_instances,
                pending_transitions: Vec::new(),
                created_at: stamp_orchestrator_template_now(),
                error_message: None,
                completed_at: None,
                stop_in_progress: false,
                active_session_ids_during_stop: None,
                stopped_session_ids_during_stop: Vec::new(),
            };
            inner.orchestrator_instances.push(orchestrator.clone());
            self.commit_locked(&mut inner).map_err(|err| {
                ApiError::internal(format!("failed to persist orchestrator instance: {err:#}"))
            })?;
            (self.immutable_state_snapshot_locked(&inner), orchestrator)
        };
        Ok(CreateOrchestratorInstanceResponse {
            orchestrator,
            state: state.materialize(),
        })
    }
}

/// Lists orchestrator instances.
pub(crate) async fn list_orchestrator_instances(
    State(state): State<AppState>,
) -> Result<Json<OrchestratorInstancesResponse>, ApiError> {
    let response = run_blocking_api(move || state.list_orchestrator_instances()).await?;
    Ok(Json(response))
}

/// Gets orchestrator instance.
pub(crate) async fn get_orchestrator_instance(
    State(state): State<AppState>,
    AxumPath(instance_id): AxumPath<String>,
) -> Result<Json<OrchestratorInstanceResponse>, ApiError> {
    let response = run_blocking_api(move || state.get_orchestrator_instance(&instance_id)).await?;
    Ok(Json(response))
}

/// Creates orchestrator instance.
pub(crate) async fn create_orchestrator_instance(
    State(state): State<AppState>,
    Json(request): Json<CreateOrchestratorInstanceRequest>,
) -> Result<(StatusCode, Json<CreateOrchestratorInstanceResponse>), ApiError> {
    let response = run_blocking_api(move || state.create_orchestrator_instance(request)).await?;
    Ok((StatusCode::CREATED, Json(response)))
}

/// Pauses orchestrator instance.
pub(crate) async fn pause_orchestrator_instance(
    State(state): State<AppState>,
    AxumPath(instance_id): AxumPath<String>,
) -> Result<Json<StateResponse>, ApiError> {
    let response =
        run_blocking_api(move || state.pause_orchestrator_instance(&instance_id)).await?;
    Ok(Json(response))
}

/// Resumes orchestrator instance.
pub(crate) async fn resume_orchestrator_instance(
    State(state): State<AppState>,
    AxumPath(instance_id): AxumPath<String>,
) -> Result<Json<StateResponse>, ApiError> {
    let response =
        run_blocking_api(move || state.resume_orchestrator_instance(&instance_id)).await?;
    Ok(Json(response))
}

/// Stops orchestrator instance.
pub(crate) async fn stop_orchestrator_instance(
    State(state): State<AppState>,
    AxumPath(instance_id): AxumPath<String>,
) -> Result<Json<StateResponse>, ApiError> {
    let response = run_blocking_api(move || state.stop_orchestrator_instance(&instance_id)).await?;
    Ok(Json(response))
}
