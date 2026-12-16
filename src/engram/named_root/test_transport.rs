// Opt-in ordinary work-service model for scripted host tests. It independently
// checks named-root generation, immutable retries and observation receipts.

use crate::*;
#[derive(Default)]
pub(crate) struct TestEngramNamedRoots {
    pub(crate) bindings: BTreeMap<String, String>,
    pub(crate) runs: BTreeMap<String, String>,
    pub(crate) read_bindings: BTreeMap<String, EngramControlWorkBinding>,
    pub(crate) run_generations: BTreeMap<String, i64>,
    pub(crate) run_cuts: BTreeMap<String, i64>,
    pub(crate) project_id: Option<String>,
    pub(crate) latest: BTreeMap<String, Value>,
    pub(crate) released: BTreeMap<String, i64>,
    pub(crate) seen: BTreeMap<(String, String), (Value, Value)>,
    pub(crate) lose_next_reply: bool,
    pub(crate) refuse_next: bool,
    // A claim's current fence, opt-in. As Engram does, a Bound under any other
    // fence is refused and a named-root read of the claim reports its fence.
    pub(crate) claim_fences: BTreeMap<String, i64>,
    // The work's revision moved after the fence rose: Engram has no record of
    // that revision at the old fence, so it refuses with a mismatch instead.
    pub(crate) revision_moved: bool,
    // A read of such a claim doesn't report its fence, as from an older Engram.
    pub(crate) read_omits_claim: bool,
    // After the next stale refusal, reads of this claim go unanswered.
    pub(crate) fail_reads_after_stale_refusal: Option<String>,
    // Ordinary children are independent of historical control-session phase.
    // Populated only by an explicit, identity-checked work-session reply.
    pub(crate) work_sessions: BTreeSet<String>,
    // Opt-in ordinary service response, independent of legacy RPC scripts.
    pub(crate) work_session_read_reply: Option<Result<Value, EngramTransportError>>,
    // Mutates the test host at an actual ordinary naming refusal boundary.
    pub(crate) on_bind_refusal: Option<Box<dyn FnOnce() + Send>>,
    pub(crate) root_reads: BTreeMap<String, Value>,
    pub(crate) scripted_root_reads: BTreeMap<String, std::collections::VecDeque<Value>>,
    pub(crate) root_read_failures: BTreeSet<String>,
    // Engram's own error for a named-root read of a claim, as sent on the
    // wire (`code`, `message`, optional typed `reason`).
    pub(crate) root_read_errors: BTreeMap<String, Value>,
    // Runs once while such an error is being served, before it reaches the
    // host: the host changing under a refused read.
    pub(crate) on_root_read_error: Option<Box<dyn FnOnce() + Send>>,
    // First producer recording of a request, including a lost reply. This
    // notice is not local durability acknowledgement or verification credit.
    pub(crate) observation_notices: Option<mpsc::Sender<Value>>,
    pub(crate) observations: BTreeMap<(String, String), (Value, Value)>,
    pub(crate) lose_next_observation_reply: bool,
    pub(crate) refuse_next_observation_policy: bool,
}

impl TestEngramNamedRoots {
    pub(crate) fn register(&mut self, binding: &EngramControlWorkBinding) {
        self.runs
            .insert(binding.claim_id.clone(), binding.run_id.clone());
        if !self.run_generations.contains_key(&binding.run_id) {
            let next = self
                .read_bindings
                .values()
                .filter(|previous| previous.work_id == binding.work_id)
                .filter_map(|previous| self.run_generations.get(&previous.run_id))
                .copied()
                .max()
                .unwrap_or(0)
                + 1;
            self.run_generations.insert(binding.run_id.clone(), next);
        }
        self.read_bindings
            .insert(binding.claim_id.clone(), binding.clone());
        // Registering a held claim models its already-existing run feed.
        self.run_cuts.entry(binding.run_id.clone()).or_insert(1);
    }

    pub(crate) fn state(&self, session: &str) -> Value {
        if let Some(read) = self
            .bindings
            .get(session)
            .and_then(|claim| self.root_reads.get(claim))
        {
            return read["named_root"].clone();
        }
        if let Some(generation) = self
            .bindings
            .get(session)
            .and_then(|claim| self.released.get(claim))
        {
            return json!({"state":"unbound_by_release", "last_generation":generation, "released_at_position":100});
        }
        self.bindings
            .get(session)
            .and_then(|claim| self.latest.get(claim))
            .map_or(json!({"state":"none"}), |event| {
                if event["kind"] == "ended" {
                    json!({"state":"none"})
                } else {
                    let named_at =
                        chrono::DateTime::parse_from_rfc3339(event["named_at"].as_str().unwrap())
                            .unwrap()
                            .with_timezone(&chrono::Utc)
                            .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
                    json!({"state":"bound", "workspace_id":event["workspace_id"],
                    "generation":event["generation"], "named_at":named_at})
                }
            })
    }

    pub(crate) fn request(
        &mut self,
        session: &str,
        request: &EngramControlRequest,
    ) -> Option<Result<Value, EngramTransportError>> {
        let mut wire = serde_json::to_value(request).unwrap();
        assert!(
            wire.get("routing_token").is_none(),
            "a current work-service request must not carry a removed credential"
        );
        if matches!(request, EngramControlRequest::WorkSessionRead { .. }) {
            if let Some(mut reply) = self.work_session_read_reply.clone() {
                if let Ok(value) = &mut reply {
                    self.annotate(session, request, value);
                }
                return Some(reply);
            }
        }
        if let EngramControlRequest::ExecutionObserve { observation, .. } = request {
            if std::mem::take(&mut self.refuse_next_observation_policy) {
                return Some(Err(EngramTransportError::remote(EngramControlErrorBody {
                    code: "execution_observation_policy_basis_mismatch".to_owned(),
                    message: "fixture definitive policy mismatch".to_owned(),
                })));
            }
            let key = (session.to_owned(), observation.idempotency_key.clone());
            if let Some((original, receipt)) = self.observations.get(&key) {
                if original != &wire {
                    return Some(Err(EngramTransportError::protocol(
                        "observation retry changed its content",
                    )));
                }
                // A committed idempotent reply can be lost on a retry too.
                return Some(if std::mem::take(&mut self.lose_next_observation_reply) {
                    Err(EngramTransportError::transport(
                        "fixture lost repeated observation reply",
                    ))
                } else {
                    Ok(receipt.clone())
                });
            }
            let claim = self.bindings.get(session);
            let binding = claim.and_then(|claim| self.read_bindings.get(claim));
            let current: EngramNamedRootState =
                serde_json::from_value(self.state(session)).unwrap();
            let root_matches = match (&observation.root_basis.state, &current) {
                (EngramObservationRootState::None {}, EngramNamedRootState::None) => true,
                (
                    EngramObservationRootState::Bound {
                        workspace_id,
                        generation,
                        named_at,
                    },
                    EngramNamedRootState::Bound {
                        workspace_id: actual_workspace,
                        generation: actual_generation,
                        named_at: actual_time,
                    },
                ) => {
                    workspace_id == actual_workspace
                        && generation == actual_generation
                        && engram_named_at_matches(named_at, actual_time)
                }
                (
                    EngramObservationRootState::UnboundByRelease {
                        last_generation,
                        released_at_position,
                    },
                    EngramNamedRootState::UnboundByRelease {
                        last_generation: actual_generation,
                        released_at_position: actual_position,
                    },
                ) => {
                    last_generation == actual_generation && released_at_position == actual_position
                }
                _ => false,
            };
            // The real producer accepts historical unadmitted observations
            // without an open grant; accounting and settlement are independent.
            if binding != Some(&observation.binding) {
                return Some(Err(EngramTransportError::protocol(
                    "observation has no matching historical fixture scope",
                )));
            }
            let latest_event = claim.and_then(|claim| {
                self.root_reads
                    .get(claim)
                    .and_then(|read| read["latest_event"]["event"].as_str().map(str::to_owned))
                    .or_else(|| {
                        self.latest
                            .get(claim)
                            .and_then(|event| event["event"].as_str().map(str::to_owned))
                    })
            });
            let root_moved = !root_matches || latest_event != observation.root_basis.latest_event;
            let next = self
                .run_cuts
                .entry(observation.binding.run_id.clone())
                .or_insert(1);
            *next += 1;
            let id = format!("{:032x}", 1000 + self.observations.len());
            let checks: Vec<&EngramObservedCheck> = match &observation.occurrence {
                EngramInterTurnOccurrence::UnadmittedTurn {
                    observed_checks, ..
                } => observed_checks.iter().collect(),
                EngramInterTurnOccurrence::ObservedCheck { check, .. } => vec![check],
                _ => Vec::new(),
            };
            let observed_checks: Vec<_> = checks
                .into_iter()
                .map(|check| json!({"host_check_id":check.host_check_id, "credit":"uncredited"}))
                .collect();
            let accounting = if root_moved {
                json!({"kind":"audit_only", "reason":"root_basis_moved"})
            } else {
                match &observation.occurrence {
                    EngramInterTurnOccurrence::SourceSighting { .. } => json!({"kind":"sighting"}),
                    EngramInterTurnOccurrence::UnadmittedTurn {
                        source_change: None,
                        ..
                    }
                    | EngramInterTurnOccurrence::ObservedCheck { .. } => {
                        json!({"kind":"no_source_change"})
                    }
                    _ => json!({"kind":"source_change", "source_change":id}),
                }
            };
            let receipt = json!({ "decision": "recorded", "observation": id,
                "position": {"feed": {"kind": "run_execution", "id": observation.binding.run_id}, "position": *next},
                "observing_session": session, "binding": observation.binding, "admission": "unadmitted",
                "causality": observation.causality, "policy_basis": observation.policy_basis,
                "accounting": accounting,
                "opened_obligations": [], "observed_checks": observed_checks,
                "recorded_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true) });
            self.observations
                .insert(key, (wire.clone(), receipt.clone()));
            if let Some(notices) = &self.observation_notices {
                let _ = notices.send(wire);
            }
            return Some(if std::mem::take(&mut self.lose_next_observation_reply) {
                Err(EngramTransportError::transport(
                    "fixture lost accounted observation reply",
                ))
            } else {
                Ok(receipt)
            });
        }
        if wire["operation"] == "named_root_read" {
            if self
                .root_read_failures
                .contains(wire["claim_id"].as_str().unwrap())
            {
                return Some(Err(EngramTransportError::transport(
                    "claim reader timed out",
                )));
            }
            if let Some(error) = self
                .root_read_errors
                .get(wire["claim_id"].as_str().unwrap())
            {
                let error: EngramControlErrorWire = serde_json::from_value(error.clone()).unwrap();
                if let Some(meanwhile) = self.on_root_read_error.take() {
                    meanwhile();
                }
                return Some(Err(EngramTransportError::remote(error.into_body())));
            }
            let claim = wire["claim_id"].as_str().unwrap();
            if let Some(read) = self
                .scripted_root_reads
                .get_mut(claim)
                .and_then(|queue| queue.pop_front())
            {
                if let (Some(run), Some(cut)) = (
                    read["run_id"].as_str(),
                    read["read_cut"]["position"].as_i64(),
                ) {
                    let entry = self.run_cuts.entry(run.to_owned()).or_default();
                    *entry = (*entry).max(cut);
                }
                return Some(Ok(read));
            }
            if let Some(read) = self.root_reads.get(claim) {
                if let (Some(run), Some(cut)) = (
                    read["run_id"].as_str(),
                    read["read_cut"]["position"].as_i64(),
                ) {
                    let entry = self.run_cuts.entry(run.to_owned()).or_default();
                    *entry = (*entry).max(cut);
                }
                return Some(Ok(read.clone()));
            }
            let Some(binding) = self.read_bindings.get(claim) else {
                return Some(Err(EngramTransportError::transport(
                    "claim reader unavailable",
                )));
            };
            let latest = self.latest.get(claim);
            let root = latest.map_or(json!({"state":"none"}), |latest| {
                if let Some(generation) = self.released.get(claim) {
                    json!({"state":"unbound_by_release", "last_generation":generation, "released_at_position":100})
                } else if latest["kind"] == "ended" {json!({"state":"none"})}
                else {json!({"state":"bound", "workspace_id":latest["workspace_id"],
                    "generation":latest["generation"], "named_at":latest["named_at"]})}
            });
            let position =
                latest.map_or(0, |event| event["position"]["position"].as_i64().unwrap());
            let cut = self.run_cuts.entry(binding.run_id.clone()).or_default();
            *cut = (*cut).max(if self.released.contains_key(claim) {
                100
            } else {
                position
            });
            let fence = self
                .claim_fences
                .get(claim)
                .filter(|_| !self.read_omits_claim);
            let mut read = json!({"project_id":self.project_id.as_deref().unwrap_or("github.com/example/source-root"), "work_id":binding.work_id,
                "root_execution_id":binding.root_execution_id,"run_id":binding.run_id,"claim_id":binding.claim_id,
                "run":{"state":if self.released.contains_key(claim) { "open" } else { "claimed" },
                    "generation":self.run_generations[&binding.run_id]},
                "named_root":root, "latest_event":latest.map(|event| json!({"event":event["event"],
                    "position":event["position"],"kind":event["kind"],"generation":event["generation"],
                    "workspace_id":event["workspace_id"],"named_at":event["named_at"]})),
                "read_cut":{"feed":{"kind":"run_execution", "id":binding.run_id},
                    "position":*cut}
            });
            if let Some(fence) = fence {
                read["claim"] = json!({"state":"active", "fence":fence});
            }
            return Some(Ok(read));
        }
        if wire["operation"] != "named_root_bind" {
            return None;
        }
        let key = (
            session.to_owned(),
            wire["idempotency_key"].as_str().unwrap().to_owned(),
        );
        if let Some((intent, receipt)) = self.seen.get(&key) {
            return Some(if intent == &wire {
                Ok(receipt.clone())
            } else {
                Err(EngramTransportError::remote(EngramControlErrorBody {
                    code: "control_operation_idempotency_conflict".to_owned(),
                    message: "intent changed".to_owned(),
                }))
            });
        }
        let claim = wire["claim_id"].as_str().unwrap().to_owned();
        let generation = wire["generation"].as_i64().unwrap();
        let Some(run) = self.runs.get(&claim) else {
            return Some(Err(EngramTransportError::remote(EngramControlErrorBody {
                code: "named_root_binding_refused".to_owned(),
                message: "claim has no registered run".to_owned(),
            })));
        };
        if wire["kind"] == "bound"
            && self
                .claim_fences
                .get(&claim)
                .is_some_and(|fence| wire["claim_fence"] != *fence)
        {
            if let Some(unanswered) = self.fail_reads_after_stale_refusal.take() {
                self.root_read_failures.insert(unanswered);
            }
            return Some(Err(EngramTransportError::remote(if self.revision_moved {
                EngramControlErrorBody {
                    code: "work_claim_mismatch".to_owned(),
                    message: "claim does not match the work".to_owned(),
                }
            } else {
                EngramControlErrorBody {
                    code: "named_root_binding_refused".to_owned(),
                    message: "work binding is stale; reread the current claim association"
                        .to_owned(),
                }
            })));
        }
        let previous = self.latest.get(&claim);
        let valid = generation > 0
            && if wire["kind"] == "bound" {
                wire.get("end_reason").is_none()
                    && previous.is_none_or(|p| generation > p["generation"].as_i64().unwrap())
            } else {
                previous.is_some_and(|p| {
                    p["kind"] == "bound"
                        && wire["generation"] == p["generation"]
                        && wire["workspace_id"] == p["workspace_id"]
                        && wire["named_at"] == p["named_at"]
                        && (wire["end_reason"] != "explicit_clear" || p["reporter"] == session)
                })
            };
        if !valid || std::mem::take(&mut self.refuse_next) {
            if let Some(meanwhile) = self.on_bind_refusal.take() {
                meanwhile();
            }
            return Some(Err(EngramTransportError::remote(EngramControlErrorBody {
                code: "named_root_binding_refused".to_owned(),
                message: "invalid root transition".to_owned(),
            })));
        }
        let next_position = self
            .run_cuts
            .get(run)
            .copied()
            .unwrap_or(0)
            .max(self.seen.len() as i64)
            + 1;
        self.run_cuts.insert(run.clone(), next_position);
        let receipt = json!({"event":format!("{:032x}", self.seen.len()+1),
            "position":{"feed":{"kind":"run_execution", "id":run},
                "position":next_position}, "workspace_id":wire["workspace_id"],
            "generation":generation, "kind":wire["kind"]});
        self.seen.insert(key, (wire.clone(), receipt.clone()));
        self.released.remove(&claim);
        wire["reporter"] = json!(session);
        wire["event"] = receipt["event"].clone();
        wire["position"] = receipt["position"].clone();
        self.latest.insert(claim.clone(), wire);
        self.root_reads.remove(&claim);
        Some(if std::mem::take(&mut self.lose_next_reply) {
            Err(EngramTransportError::transport(
                "fixture lost reply after durable event",
            ))
        } else {
            Ok(receipt)
        })
    }

    fn annotate(&mut self, session: &str, request: &EngramControlRequest, reply: &mut Value) {
        if matches!(request, EngramControlRequest::WorkSessionRead { .. })
            && reply["work_session"] == true
            && reply["session_id"] == session
            && reply["project_id"]
                == self
                    .project_id
                    .as_deref()
                    .unwrap_or("github.com/example/source-root")
            && engram_reply_supports_host_work(reply)
        {
            self.work_sessions.insert(session.to_owned());
        }
    }
}

impl ScriptedEngramControlTransport {
    pub(crate) fn register_named_root_run(&self, binding: &EngramControlWorkBinding) {
        self.named_roots
            .lock()
            .unwrap()
            .get_or_insert_with(TestEngramNamedRoots::default)
            .register(binding);
    }

    pub(crate) fn enable_named_roots(&self, session: &str, binding: &EngramControlWorkBinding) {
        let mut roots = self.named_roots.lock().unwrap();
        let roots = roots.get_or_insert_with(TestEngramNamedRoots::default);
        roots
            .bindings
            .insert(session.to_owned(), binding.claim_id.clone());
        roots.register(binding);
    }
}
