// Resolves an explicit message selection through the existing mailbox reader.
// The registration owner publishes custody and its ACK in its existing write.

use crate::api::run_blocking_api;
use crate::federation::mailbox::federation_mailbox_root_locked;
use crate::federation::registry::{FederationPeerSnapshot, federation_snapshot_locked};
use crate::mailbox_relay::{
    MailboxRelayLocator, MailboxRelayPrincipal, same_mailbox_relay_enrollment,
};
use crate::mailbox_test_request::{
    MailboxTestInputUse, MailboxTestMode, TestRunCausalRequest,
    mailbox_test_message_selector_valid, validate_mailbox_test_payload,
};
use crate::mailboxes::{MailboxMessage, mailbox_api_error};
use crate::state::{AppState, StateInner};
use crate::test_run::TestRunDisk;
use crate::test_run::named_root::test_run_request_is_committed_input;
use crate::test_run::observations::TestRunCommandObservation;
use crate::test_run::registration::{
    TestRunCausalBinding, TestRunRegistration, test_run_typed_launch_stamp,
};
use crate::test_run::selected_launch::{SelectedLauncherEvidence, selected_codex_process_identity};
use crate::test_run::typed_launch::{
    TypedLauncherEvidence, current_typed_launch_turn, validate_retained_causal_binding_for_request,
};
use crate::wire::ApiError;
use anyhow::Result;
use serde_json::Value;
use std::path::Path as FsPath;
use uuid::Uuid;

#[derive(Clone, Debug)]
pub(crate) enum CausalLauncherEvidence {
    TypedWake(TypedLauncherEvidence),
    SelectedLaunch(SelectedLauncherEvidence),
}

impl CausalLauncherEvidence {
    pub(crate) fn binding(&self) -> &TestRunCausalBinding {
        match self {
            Self::TypedWake(evidence) => &evidence.binding,
            Self::SelectedLaunch(evidence) => &evidence.binding,
        }
    }

    pub(crate) fn expected_runner(&self) -> Option<&MailboxRelayPrincipal> {
        match self {
            Self::TypedWake(evidence) => Some(&evidence.request.runner),
            Self::SelectedLaunch(_) => None,
        }
    }

    pub(crate) fn validate_current_locked(
        &self,
        inner: &StateInner,
        session: &str,
    ) -> Result<(), ApiError> {
        match self {
            Self::TypedWake(evidence) => evidence.validate_current_locked(inner, session),
            Self::SelectedLaunch(evidence) => evidence.validate_current_locked(inner, session),
        }
    }

    pub(crate) fn validate_request(
        &self,
        request: &Value,
        run_directory: &FsPath,
        disk: &TestRunDisk,
    ) -> Result<(), ApiError> {
        match self {
            Self::TypedWake(evidence) => evidence.validate_request(request, run_directory, disk),
            Self::SelectedLaunch(evidence) => {
                evidence.validate_request(request, run_directory, disk)
            }
        }
    }

    pub(crate) fn observation(
        &self,
        inner: &StateInner,
        registration: &TestRunRegistration,
    ) -> Result<TestRunCommandObservation, ApiError> {
        match self {
            Self::TypedWake(evidence) => evidence.observation(inner, registration),
            Self::SelectedLaunch(evidence) => evidence.observation(inner, registration),
        }
    }
}

pub(crate) enum TestRunCausalAdmission {
    Direct,
    Api {
        selector: Option<String>,
        message: Option<TestRunSelectedMessage>,
        typed_stamp: Option<Uuid>,
        typed_launch: Option<CausalLauncherEvidence>,
        codex_process: Option<(String, String)>,
    },
}

impl TestRunCausalAdmission {
    pub(crate) fn codex_process(&self) -> Option<&(String, String)> {
        match self {
            Self::Direct => None,
            Self::Api { codex_process, .. } => codex_process.as_ref(),
        }
    }
}

pub(crate) struct TestRunSelectedMessage {
    pub(crate) selector: String,
    pub(crate) canonical: String,
    pub(crate) message: MailboxMessage,
    pub(crate) runner: MailboxRelayPrincipal,
    pub(crate) project_id: String,
    pub(crate) peer: Option<FederationPeerSnapshot>,
}

pub(crate) struct TestRunCausalCapture {
    pub(crate) causal: TestRunCausalRequest,
    pub(crate) project_id: String,
    pub(crate) peer: Option<FederationPeerSnapshot>,
    pub(crate) typed_launch: Option<CausalLauncherEvidence>,
}

pub(crate) fn test_run_request_message_id(request: &Value) -> Result<Option<&str>, ApiError> {
    let Some(value) = request.get("requestMessageId") else {
        return Ok(None);
    };
    value
        .as_str()
        .filter(|value| mailbox_test_message_selector_valid(value))
        .map(Some)
        .ok_or_else(|| ApiError::bad_request("invalid_request: malformed requestMessageId"))
}

pub(crate) fn test_run_causal_request(
    registration: &TestRunRegistration,
) -> Option<&TestRunCausalRequest> {
    registration.native_origin.as_ref()?.causal_request.as_ref()
}

pub(crate) fn test_run_retained_registration<'a>(
    inner: &'a StateInner,
    run: &str,
) -> Option<&'a TestRunRegistration> {
    inner
        .test_run_registrations
        .get(run)
        .or_else(|| inner.test_run_compacted.get(run)?.registration.as_ref())
}

impl TestRunCausalCapture {
    pub(crate) fn validate_authority_locked(
        &self,
        inner: &StateInner,
        session: &str,
    ) -> Result<(), ApiError> {
        let record = federation_mailbox_root_locked(inner, session)?;
        let runner = &self.causal.runner;
        if runner.native_session_id != session
            || record.federation_native_creation_id != runner.native_creation_id
            || inner.federation.local.as_ref() != Some(&runner.host)
            || record.session.project_id.as_deref() != Some(&self.project_id)
        {
            return Err(ApiError::conflict(
                "selected test-request runner identity or project changed",
            ));
        }
        if let Some(peer) = &self.peer {
            let now = federation_snapshot_locked(inner, &peer.peer.host_id)?;
            if !same_mailbox_relay_enrollment(peer, &now) {
                return Err(ApiError::conflict(
                    "selected test-request authenticated peer changed",
                ));
            }
        }
        if let Some(launch) = &self.typed_launch {
            launch.validate_current_locked(inner, session)?;
        }
        Ok(())
    }

    pub(crate) fn validate_locked(
        &self,
        inner: &StateInner,
        session: &str,
        run: &str,
    ) -> Result<(), ApiError> {
        self.validate_authority_locked(inner, session)?;
        // Both maps are durable survivors of this same registration owner.
        // This check and insertion share StateInner; concurrent new runs cannot
        // consume one request twice. No separate reservation ledger is needed.
        for earlier in inner.test_run_registrations.values().chain(
            inner
                .test_run_compacted
                .values()
                .filter_map(|row| row.registration.as_ref()),
        ) {
            if earlier.run_id == run {
                continue;
            }
            if test_run_causal_request(earlier).is_some_and(|old| {
                old.payload.requester == self.causal.payload.requester
                    && old.request_send_key == self.causal.request_send_key
            }) {
                return Err(ApiError::conflict(
                    "selected test request is already consumed by another run; replacement needs a new message",
                ));
            }
        }
        Ok(())
    }
}

impl AppState {
    fn selected_test_project(&self, session: &str) -> Result<String, ApiError> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        federation_mailbox_root_locked(&inner, session)?
            .session
            .project_id
            .clone()
            .ok_or_else(|| ApiError::conflict("selected test-request runner has no local project"))
    }

    fn selected_local_test_message(
        &self,
        session: &str,
        selector: &str,
    ) -> Result<TestRunSelectedMessage, ApiError> {
        if MailboxRelayLocator::decode(selector, true)?.is_some() {
            return Err(ApiError::conflict(
                "selected remote message requires the authenticated registration route",
            ));
        }
        let runner = self.native_mailbox_relay_descriptor(session)?.principal;
        let message = self
            .mailbox_store
            .read_message(session, selector)
            .map_err(mailbox_api_error)?;
        Ok(TestRunSelectedMessage {
            selector: selector.to_owned(),
            canonical: selector.to_owned(),
            message,
            runner,
            project_id: self.selected_test_project(session)?,
            peer: None,
        })
    }

    pub(crate) async fn prepare_test_run_causal_admission(
        &self,
        session: &str,
        run: &str,
        mut selector: Option<String>,
        typed_stamp: Option<Uuid>,
        run_directory: &str,
        codex_process: Option<(String, String)>,
    ) -> Result<TestRunCausalAdmission, ApiError> {
        let mut typed_launch = None;
        if typed_stamp.is_some() && selector.is_some() {
            return Err(ApiError::bad_request(
                "typed launch cannot supply an explicit request selector",
            ));
        }
        if codex_process.is_some() && selector.is_none() {
            return Err(ApiError::bad_request(
                "Codex launch headers on test-run registration require requestMessageId",
            ));
        }
        if selector
            .as_deref()
            .is_some_and(|id| !mailbox_test_message_selector_valid(id))
        {
            return Err(ApiError::bad_request(
                "invalid_request: malformed requestMessageId",
            ));
        }
        if selector.is_some() || typed_stamp.is_some() {
            let app = self.clone();
            let session = session.to_owned();
            let run = run.to_owned();
            let selected = selector.clone();
            let provided_process = codex_process
                .as_ref()
                .map(|(thread, call)| selected_codex_process_identity(thread, call));
            let retained = run_blocking_api(move || {
                let inner = app.inner.lock().expect("state mutex poisoned");
                let Some(earlier) = test_run_retained_registration(&inner, &run) else {
                    return Ok(None);
                };
                let causal = test_run_causal_request(earlier)
                    .filter(|old| {
                        selected
                            .as_ref()
                            .is_none_or(|id| id == &old.request_message_id)
                    })
                    .filter(|_| {
                        earlier.initiating_session_id == session
                            && earlier
                                .causal_binding
                                .as_ref()
                                .and_then(TestRunCausalBinding::launch_stamp)
                                == typed_stamp
                    })
                    .ok_or_else(|| {
                        ApiError::conflict(
                            "an existing run cannot adopt or change its original test request",
                        )
                    })?;
                validate_retained_causal_binding_for_request(
                    earlier,
                    typed_stamp,
                    provided_process.as_deref(),
                )?;
                // A pending pair still needs a live launcher and the original
                // home read before it can be admitted, even after reload.
                Ok(
                    (earlier.causal_binding.is_none() || earlier.typed_launch_admitted)
                        .then(|| causal.request_message_id.clone()),
                )
            })
            .await?;
            if retained.is_some() {
                return Ok(TestRunCausalAdmission::Api {
                    selector: retained,
                    message: None,
                    typed_stamp,
                    typed_launch: None,
                    codex_process,
                });
            }
        }
        if let Some(stamp) = typed_stamp {
            let evidence = self
                .wait_for_typed_launcher(session, stamp, run_directory)
                .await?;
            selector = Some(evidence.request.selector.clone());
            typed_launch = Some(CausalLauncherEvidence::TypedWake(evidence));
        } else if let Some(value) = selector.as_deref() {
            typed_launch = self
                .codex_selected_launch_for_process(session, value, codex_process.clone())
                .await?
                .map(CausalLauncherEvidence::SelectedLaunch);
        }
        let Some(value) = selector.as_deref() else {
            return Ok(TestRunCausalAdmission::Api {
                selector,
                message: None,
                typed_stamp,
                typed_launch,
                codex_process,
            });
        };
        let message = if let Some(locator) = MailboxRelayLocator::decode(value, true)? {
            let app = self.clone();
            let session_id = session.to_owned();
            let home = locator.home.host.clone();
            let (runner, project_id, peer) = run_blocking_api(move || {
                let runner = app.native_mailbox_relay_descriptor(&session_id)?.principal;
                let inner = app.inner.lock().expect("state mutex poisoned");
                let project_id = federation_mailbox_root_locked(&inner, &session_id)?
                    .session
                    .project_id
                    .clone()
                    .ok_or_else(|| {
                        ApiError::conflict("selected test-request runner has no local project")
                    })?;
                let peer = (home != runner.host)
                    .then(|| federation_snapshot_locked(&inner, &home.host_id))
                    .transpose()?;
                Ok((runner, project_id, peer))
            })
            .await?;
            let canonical = locator.id.clone();
            let message = self
                .read_native_mailbox_relay_message(session, locator)
                .await?;
            TestRunSelectedMessage {
                selector: value.to_owned(),
                canonical,
                message,
                runner,
                project_id,
                peer,
            }
        } else {
            let app = self.clone();
            let session = session.to_owned();
            let selector = value.to_owned();
            run_blocking_api(move || app.selected_local_test_message(&session, &selector)).await?
        };
        Ok(TestRunCausalAdmission::Api {
            selector,
            message: Some(message),
            typed_stamp,
            typed_launch,
            codex_process,
        })
    }

    pub(crate) fn resolve_test_run_causal_admission(
        &self,
        session: &str,
        run: &str,
        request: &Value,
        identity: &str,
        admission: TestRunCausalAdmission,
    ) -> Result<Option<TestRunCausalCapture>, ApiError> {
        let explicit = test_run_request_message_id(request)?;
        let stamp = test_run_typed_launch_stamp(request)?;
        let (selector, prepared, typed_launch, codex_process) = match admission {
            TestRunCausalAdmission::Direct if stamp.is_some() => {
                return Err(ApiError::conflict(
                    "typed launch requires its original host admission",
                ));
            }
            TestRunCausalAdmission::Direct => (explicit.map(str::to_owned), None, None, None),
            TestRunCausalAdmission::Api {
                selector,
                message,
                typed_stamp,
                typed_launch,
                codex_process,
            } => {
                if typed_stamp != stamp
                    || (stamp.is_none() && selector.as_deref() != explicit)
                    || (stamp.is_some() && (explicit.is_some() || selector.is_none()))
                {
                    return Err(ApiError::conflict(
                        "registration selector differs from its immutable launcher request",
                    ));
                }
                if selector.is_none()
                    && test_run_request_is_committed_input(request)
                    && request.get("detached").and_then(Value::as_bool) == Some(false)
                    && request.get("full").and_then(Value::as_bool).is_some()
                    && request.get("scope").is_none()
                    && request.get("liveEngram").is_none()
                {
                    let inner = self.inner.lock().expect("state mutex poisoned");
                    if test_run_retained_registration(&inner, run).is_none()
                        && current_typed_launch_turn(&inner, session).is_some()
                    {
                        return Err(ApiError::conflict(
                            "typed launch requires its original startup stamp; no tests started",
                        ));
                    }
                }
                (selector, message, typed_launch, codex_process)
            }
        };
        let Some(selector) = selector.as_deref() else {
            return Ok(None);
        };
        let current_runner = self.native_mailbox_relay_descriptor(session)?.principal;
        {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if let Some(earlier) = test_run_retained_registration(&inner, run) {
                if earlier.request_identity != identity
                    || earlier.initiating_session_id != session
                    || earlier
                        .causal_binding
                        .as_ref()
                        .and_then(TestRunCausalBinding::launch_stamp)
                        != stamp
                {
                    return Err(ApiError::conflict(
                        "existing test run has different immutable content",
                    ));
                }
                if matches!(
                    earlier.causal_binding.as_ref(),
                    Some(TestRunCausalBinding::SelectedLaunch { .. })
                ) {
                    let provided = codex_process
                        .as_ref()
                        .map(|(thread, call)| selected_codex_process_identity(thread, call));
                    let expected_process = earlier
                        .causal_binding
                        .as_ref()
                        .and_then(TestRunCausalBinding::selected_process_identity);
                    if expected_process.is_none() || expected_process != provided.as_deref() {
                        return Err(ApiError::conflict(
                            "selected registration replay does not match the original Codex command identity; no tests started",
                        ));
                    }
                } else if codex_process.is_some() && earlier.causal_binding.is_none() {
                    return Err(ApiError::conflict(
                        "an existing unbound run cannot adopt a Codex launch binding",
                    ));
                }
                let causal = test_run_causal_request(earlier)
                    .filter(|old| old.request_message_id == selector)
                    .ok_or_else(|| ApiError::conflict("ordinary run cannot adopt a later request"))?
                    .clone();
                if causal.runner != current_runner {
                    return Err(ApiError::conflict(
                        "retained test-request runner or store was replaced",
                    ));
                }
                let capture = TestRunCausalCapture {
                    causal,
                    project_id: earlier.project_id.clone().ok_or_else(|| {
                        ApiError::conflict("retained request project unavailable")
                    })?,
                    peer: prepared.as_ref().and_then(|message| message.peer.clone()),
                    typed_launch,
                };
                capture.validate_locked(&inner, session, run)?;
                return Ok(Some(capture));
            }
        }
        let selected = match prepared {
            Some(message) => message,
            None => self.selected_local_test_message(session, selector)?,
        };
        if selected.selector != selector || selected.message.id != selector {
            return Err(ApiError::conflict(
                "selected mailbox read returned another original message",
            ));
        }
        if selected.runner != current_runner
            || typed_launch
                .as_ref()
                .and_then(CausalLauncherEvidence::expected_runner)
                .is_some_and(|runner| runner != &current_runner)
        {
            return Err(ApiError::conflict(
                "selected test-request runner or store changed during its read",
            ));
        }
        let payload = selected.message.test_request.ok_or_else(|| {
            ApiError::conflict("selected message has no host-owned typed test request")
        })?;
        validate_mailbox_test_payload(&payload)?;
        if payload.recipient.as_ref() != Some(&selected.runner)
            || ![
                selected.runner.native_session_id.as_str(),
                selected.runner.participant_key().as_str(),
            ]
            .contains(&selected.message.target_session_id.as_str())
            || ![
                payload.requester.native_session_id.as_str(),
                payload.requester.participant_key().as_str(),
            ]
            .contains(&selected.message.sender_session_id.as_str())
        {
            return Err(ApiError::conflict(
                "selected test request belongs to another native recipient or sender",
            ));
        }
        if !selected.message.idempotency_key.is_empty()
            && selected.message.idempotency_key != payload.request_send_key
        {
            return Err(ApiError::conflict(
                "selected request send key differs from retained message",
            ));
        }
        let expected_full = payload.mode == MailboxTestMode::Full;
        if request.get("full").and_then(Value::as_bool) != Some(expected_full) {
            return Err(ApiError::conflict(
                "selected test request requires its exact original full/focused mode",
            ));
        }
        if payload.targets.iter().any(|target| {
            matches!(
                &target.target.r#use,
                MailboxTestInputUse::CommittedInput { .. }
            )
        }) && !test_run_request_is_committed_input(request)
        {
            return Err(ApiError::conflict(
                "selected committed-input request requires committed launcher input",
            ));
        }
        // Actual tested commit/tree and qualification are settled from native
        // completion later. Registration invents no source measurement.
        let causal = TestRunCausalRequest {
            request_message_id: selector.to_owned(),
            canonical_message_id: selected.canonical,
            request_send_key: payload.request_send_key.clone(),
            runner: selected.runner,
            payload,
        };
        let capture = TestRunCausalCapture {
            causal,
            project_id: selected.project_id,
            peer: selected.peer,
            typed_launch,
        };
        let inner = self.inner.lock().expect("state mutex poisoned");
        capture.validate_locked(&inner, session, run)?;
        Ok(Some(capture))
    }
}
