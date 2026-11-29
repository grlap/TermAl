use super::*;

struct VerificationPages {
    binding: Option<Value>,
    pages: Mutex<std::collections::VecDeque<Value>>,
    requests: Mutex<Vec<Value>>,
}

impl EngramControlTransport for VerificationPages {
    fn request(
        &self,
        connection: &EngramConnectionConfig,
        request: &EngramControlRequest,
        _: Duration,
    ) -> Result<Value, EngramTransportError> {
        if matches!(request, EngramControlRequest::WorkSessionRead { .. }) {
            return Ok(
                json!({"project_id":"established-project", "session_id":connection.session_id,
                "work_session":true, "capabilities":["host_work_v1", "verification_record_v1"]}),
            );
        }
        if let EngramControlRequest::NamedRootSightingRead {
            work_ref,
            run_id,
            run_cut,
        } = request
        {
            return Ok(scripted_no_root_sighting(
                connection, work_ref, run_id, *run_cut,
            ));
        }
        if let EngramControlRequest::AcceptanceBindingRead {
            expected_work_revision,
            ..
        } = request
        {
            let binding = self.binding.as_ref().expect("unexpected binding read");
            assert_eq!(binding["basis"]["work_revision"], *expected_work_revision);
            return Ok(binding.clone());
        }
        self.next_verification_page(request)
    }

    fn shutdown_session(&self, _: &str) {}
}

impl VerificationPages {
    fn next_verification_page(
        &self,
        request: &EngramControlRequest,
    ) -> Result<Value, EngramTransportError> {
        assert!(matches!(
            request,
            EngramControlRequest::AcceptanceVerificationRead { .. }
        ));
        self.requests
            .lock()
            .unwrap()
            .push(serde_json::to_value(request).unwrap());
        let page = self
            .pages
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected private page request");
        if let Some(code) = page.get("fixture_error").and_then(Value::as_str) {
            return Err(EngramTransportError::remote(EngramControlErrorBody {
                code: code.into(),
                message: "scripted private read refusal".into(),
            }));
        }
        Ok(page)
    }
}

fn row(position: i64, source: &EngramSourceId) -> Value {
    json!({
        "record":format!("{:032x}", position), "position":position, "check_kind":"test",
        "check_fingerprint":"e".repeat(64), "result":"passed",
        "source_basis":{"workspace_id":"fixture-workspace", "source_id":source},
        "producer":{"record":format!("{:032x}", position - 1), "position":position - 1,
            "outcome":"succeeded"},
        "applicability":{"kind":"git_tree", "tree":source.tree}
    })
}

fn page(rows: Vec<Value>, earlier: usize, omitted: usize, continuation: Option<&str>) -> Value {
    let (_, _, closure) = evidence_selection::canonical_binding_receipts();
    json!({"basis":closure["basis"], "criterion":2, "requirement":{"check_kind":"test"},
        "total":earlier + rows.len() + omitted, "earlier":earlier, "shown":rows.len(),
        "omitted":omitted, "rows":rows, "continuation":continuation})
}

fn read(
    pages: Vec<Value>,
) -> (
    Result<(), ApiError>,
    AcceptanceEvaluationTask,
    VerificationPages,
) {
    let transport = VerificationPages {
        binding: None,
        pages: Mutex::new(pages.into()),
        requests: Mutex::new(Vec::new()),
    };
    let (show, full, closure) = evidence_selection::canonical_binding_receipts();
    let basis = serde_json::from_value(closure["basis"].clone()).unwrap();
    let mut task = parse_acceptance_evaluation_task(show, full).unwrap();
    let now = std::time::Instant::now();
    let result = task.read_private_verification_pages(
        basis,
        now + Duration::from_secs(120),
        &|| now,
        |request, _| transport.next_verification_page(request),
    );
    (result, task, transport)
}

#[test]
fn evaluation_preparation_uses_private_rows_for_source_markers_without_exposing_identity() {
    let current = shared_source::identity();
    let mut older = current.clone();
    older.changes[0].blob = Some("f".repeat(40));
    verify_private_source_markers(current, older);
}

#[test]
fn bound_evaluation_distinguishes_complete_git_deltas_at_the_same_commit() {
    let current: EngramSourceId = serde_json::from_value(json!({
        "commit": "a".repeat(40), "tree": "b".repeat(40),
        "git_delta": { "sha256": "c".repeat(64), "dirty": false, "gitlinks": [] },
    }))
    .unwrap();
    let mut older = current.clone();
    older.git_delta.as_mut().unwrap().sha256 = "d".repeat(64);
    verify_private_source_markers(current, older);
}

fn verify_private_source_markers(current: EngramSourceId, older: EngramSourceId) {
    let (state, project, parent, root) = fixture();
    install_store(&state, &project, &root);
    source::make_workdir_a_worktree(&root);
    let captured = current.clone();
    shared_source::install_owner(&state, &project, move |_| Some(captured.clone()));
    super::super::delegation_support::install_delegation_codex_runtime(
        &state,
        "private-evidence-runtime",
    );
    let (mut show, full, closure) = evidence_selection::canonical_binding_receipts();
    show["status"]["work"]["evaluation_mode"] = json!("independent_session");
    let transport = Arc::new(VerificationPages {
        binding: Some(closure),
        pages: Mutex::new(
            vec![
                page(vec![row(4, &older)], 0, 1, Some("current-evidence")),
                page(vec![row(6, &current)], 1, 0, None),
            ]
            .into(),
        ),
        requests: Mutex::new(Vec::new()),
    });
    state.install_test_engram_transport(transport.clone());
    let response = state
        .request_acceptance_evaluation_with_runner(
            &parent,
            evaluation_request(Some(Agent::Codex)),
            |_, args, _| {
                if args.iter().any(|arg| arg == "inspect") {
                    Ok(evidence_selection::canonical_core_receipt())
                } else if args.iter().any(|arg| arg == "--full") {
                    Ok(full.clone())
                } else if args.iter().any(|arg| arg == "held") {
                    Ok(json!({"items":[], "omitted":0}))
                } else if args.first().map(String::as_str) == Some("control-policy") {
                    Ok(policy_receipt(Some(&["independent_session"])))
                } else {
                    Ok(show.clone())
                }
            },
        )
        .unwrap();
    let AcceptanceEvaluationRequestResponse::Spawned {
        delegation,
        criterion_evidence,
        ..
    } = response
    else {
        panic!("independent evaluator required");
    };
    let brief = &delegation.delegation.prompt;
    for (position, matches) in [(4, false), (6, true)] {
        let locator = format!("{position:032x}");
        let criteria: Vec<_> = criterion_evidence
            .iter()
            .filter(|association| association.locators.contains(&locator))
            .map(|association| association.criterion)
            .collect();
        assert_eq!(
            criteria,
            [2],
            "each verification belongs to the bound criterion"
        );
        assert!(
            brief.lines().any(
                |line| line.trim_start().starts_with("Criterion 2:") && line.contains(&locator)
            ),
            "the evaluator must receive the criterion association for {locator}"
        );
        let lines = brief
            .lines()
            .filter(|line| line.contains(&locator) && line.contains("(verification "))
            .collect::<Vec<_>>();
        assert!(!lines.is_empty(), "the candidate verification is included");
        assert!(
            lines
                .iter()
                .all(|line| line.contains("context only") != matches),
            "only the complete source identity can distinguish rows at the same commit"
        );
    }
    assert!(!brief.contains("private-path.txt") && !brief.contains("\"source_id\""));
    assert!(
        !serde_json::to_string(&delegation)
            .unwrap()
            .contains("private-path.txt")
    );
    let requests = transport.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1]["after"], "current-evidence");
}

#[test]
fn acceptance_request_uses_the_contract_basis_and_reads_checks_at_the_planning_revision() {
    let (state, project, parent, root) = fixture();
    install_store(&state, &project, &root);
    let (mut show, mut full, mut closure) = evidence_selection::canonical_binding_receipts();
    let mut core = evidence_selection::canonical_core_receipt();
    // Engram's safe show has the acceptance basis and shortened criteria.
    // Its full and core receipts carry the newer general work revision.
    show["status"]["work"]["acceptance"][1] = json!("Shortened criterion");
    full["work"]["revision"] = json!(9);
    full["work"]["title"] = json!("Renamed route task");
    full["work"]["acceptance"][1] = json!("The full contract requires a passing route test");
    core["status"]["work"]["revision"] = json!(9);
    closure["basis"]["work_revision"] = json!(9);
    closure["rows"][1]["binding"]["obligation"]["work_revision"] = json!(8);
    let mut private = page(vec![], 0, 0, None);
    private["basis"]["work_revision"] = json!(9);
    let transport = Arc::new(VerificationPages {
        binding: Some(closure),
        pages: Mutex::new(vec![private].into()),
        requests: Mutex::new(Vec::new()),
    });
    state.install_test_engram_transport(transport.clone());
    let response = state
        .request_acceptance_evaluation_with_runner(
            &parent,
            evaluation_request(None),
            |_, args, _| {
                if args.iter().any(|arg| arg == "inspect") {
                    Ok(core.clone())
                } else if args.iter().any(|arg| arg == "--full") {
                    Ok(full.clone())
                } else if args.iter().any(|arg| arg == "held") {
                    Ok(json!({"items":[], "omitted":0}))
                } else if args.first().map(String::as_str) == Some("control-policy") {
                    Ok(policy_receipt(Some(&["same_session"])))
                } else {
                    Ok(show.clone())
                }
            },
        )
        .unwrap();
    let wire = serde_json::to_value(response).unwrap();
    assert_eq!(wire["acceptanceBasis"], 7);
    assert_eq!(wire["evidenceBasis"], 42);
    let brief = wire["brief"].as_str().unwrap();
    assert!(brief.contains("acceptance_basis 7, evidence_basis 42"));
    assert!(brief.contains("2. The full contract requires a passing route test"));
    assert!(brief.contains("original obligation closure"));
    assert!(!brief.contains("Shortened criterion"));
    let verification_requests = transport.requests.lock().unwrap();
    assert_eq!(verification_requests.len(), 1);
    assert_eq!(verification_requests[0]["expected_work_revision"], 9);
    assert_eq!(verification_requests[0]["run_cut"], 42);
}

#[test]
fn private_verification_pages_keep_large_complete_identities_and_pin_every_request() {
    let mut source = shared_source::identity();
    source.changes = (0..300)
        .map(|i| {
            let mut change = source.changes[0].clone();
            change.path = format!("private-tree/file-{i:04}.txt");
            change
        })
        .collect();
    let first = row(2, &source);
    assert!(serde_json::to_vec(&first).unwrap().len() > 16 * 1024);
    let mut second_source = source.clone();
    second_source.submodules[0].commit = "f".repeat(40);
    let (result, task, transport) = read(vec![
        page(vec![first], 0, 1, Some("next-private-page")),
        page(vec![row(4, &second_source)], 1, 0, None),
    ]);
    result.unwrap();
    assert_eq!(task.indexed_evidence.len(), 2);
    for (entry, expected) in task.indexed_evidence.iter().zip([source, second_source]) {
        let metadata = entry.verification.as_ref().unwrap();
        let Some(AcceptanceSourceBasis::Shared(basis)) = &metadata.source_basis else {
            panic!("the full recorded identity must survive the private read");
        };
        assert_eq!(basis.source_id, expected);
        assert_eq!(
            metadata.applicability_tree.as_deref(),
            Some(expected.tree.as_str())
        );
        let (line, _) =
            acceptance_brief_evidence_line(entry, false, AcceptanceJudgedSource::default(), false);
        assert!(!line.contains("private-tree/") && !line.contains("private-path.txt"));
    }
    let requests = transport.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    for request in requests.iter() {
        assert_eq!(request["operation"], "acceptance_verification_read");
        assert_eq!(request["expected_work_revision"], 7);
        assert_eq!(request["run_cut"], 42);
        assert_eq!(request["criterion"], 2);
        assert_eq!(request["work_id"], "01a0b6c5-4b4f-7b41-9e32-edc597077acf");
        assert_eq!(request["run_id"], "01a0b6c5-4b4f-7b41-9e32-edd7dea8b369");
    }
    assert!(requests[0].get("after").is_none());
    assert_eq!(requests[1]["after"], "next-private-page");
}

#[test]
fn private_verification_pages_refuse_changed_bases_and_never_admit_partial_metadata() {
    for case in [
        "cut",
        "criterion",
        "requirement",
        "total",
        "order",
        "cursor",
        "summary",
    ] {
        let source = shared_source::identity();
        let mut first = page(vec![row(2, &source)], 0, 1, Some("private-cursor"));
        let mut second = page(vec![row(4, &source)], 1, 0, None);
        match case {
            "cut" => second["basis"]["run_cut"] = json!(43),
            "criterion" => second["criterion"] = json!(1),
            "requirement" => second["requirement"]["check_fingerprint"] = json!("f".repeat(64)),
            "total" => {
                second["total"] = json!(3);
                second["omitted"] = json!(1);
                second["continuation"] = json!("later");
            }
            "order" => second["rows"][0] = row(2, &source),
            "cursor" => {
                first["total"] = json!(3);
                first["omitted"] = json!(2);
                second["total"] = json!(3);
                second["omitted"] = json!(1);
                second["continuation"] = json!("private-cursor");
            }
            "summary" => {
                second["rows"][0]["source_basis"]["source_id"] = json!({
                "commit":source.commit, "tree":source.tree, "changes":1, "submodules":1})
            }
            _ => unreachable!(),
        }
        let (result, task, _) = read(vec![first, second]);
        assert!(result.is_err(), "{case}");
        assert!(
            task.indexed_evidence.is_empty(),
            "{case}: no prefix is usable as complete metadata"
        );
    }
}

#[test]
fn unsupported_private_verification_read_keeps_window_summaries_as_context() {
    let (result, task, _) = read(vec![json!({"fixture_error":"unsupported_operation"})]);
    result.unwrap();
    assert!(task.indexed_evidence.is_empty());
    assert!(
        task.evidence
            .iter()
            .filter_map(|entry| entry.verification.as_ref())
            .all(|metadata| metadata.source_basis.is_none())
    );
}

fn identified_private_row(bound: bool, legacy: Option<bool>) -> Value {
    let source = shared_source::identity();
    let mut value = row(4, &source);
    if bound {
        let (_, _, closure) = super::bound::bound_receipts();
        value["bound"] = closure["rows"][1]["binding"]["obligation"]["resolution"]["satisfaction"]
            ["verification"]["bound"]
            .clone();
        value["bound"]["original_position"] = json!(4);
        value["bound"]["original_basis"] = value["source_basis"].clone();
    }
    for (index, pointer) in [
        "/record",
        "/producer/record",
        "/bound/verification",
        "/bound/sighting",
    ]
    .iter()
    .enumerate()
    {
        if !bound && pointer.starts_with("/bound/") {
            continue;
        }
        *value.pointer_mut(pointer).expect("fixture record field") = json!(
            super::evidence_ids::record_id(legacy.unwrap_or(index % 2 == 0))
        );
    }
    value["check_fingerprint"] = json!(super::evidence_ids::fingerprint());
    value
}

#[test]
fn private_reads_accept_complete_current_legacy_and_mixed_identities() {
    for bound in [false, true] {
        for legacy in [Some(false), Some(true), None] {
            let value = identified_private_row(bound, legacy);
            let record = value["record"].as_str().unwrap().to_owned();
            let (result, task, _) = read(vec![page(vec![value], 0, 0, None)]);
            result.expect("complete private verification identities are accepted");
            assert_eq!(task.indexed_evidence.len(), 1);
            assert!(task.indexed_evidence[0].locator == record);
            assert!(
                task.criterion_evidence.iter().any(|association| {
                    association.criterion == 2 && association.locators.contains(&record)
                }),
                "the accepted private record remains associated with the criterion"
            );
        }
    }
}

#[test]
fn private_reads_refuse_partial_record_ids_before_projecting_metadata() {
    let id = super::evidence_ids::record_id(false);
    for bound in [false, true] {
        for pointer in [
            "/record",
            "/producer/record",
            "/bound/verification",
            "/bound/sighting",
        ] {
            if !bound && pointer.starts_with("/bound/") {
                continue;
            }
            for invalid in [
                String::new(),
                id[..12].to_owned(),
                format!("{id}12345678"),
                format!("A{}", &id[1..]),
                Uuid::new_v4().to_string(),
            ] {
                let mut value = identified_private_row(bound, None);
                *value.pointer_mut(pointer).expect("fixture record field") = json!(invalid);
                let (result, task, _) = read(vec![page(vec![value], 0, 0, None)]);
                assert!(result.is_err(), "malformed private record field: {pointer}");
                assert!(
                    task.indexed_evidence.is_empty(),
                    "no malformed record is projected"
                );
                assert!(
                    task.criterion_evidence.is_empty(),
                    "no malformed record is associated"
                );
            }
        }
    }
}

#[test]
fn private_reads_refuse_record_ids_and_prefixes_as_check_fingerprints() {
    let digest = super::evidence_ids::fingerprint();
    for bound in [false, true] {
        for invalid in [
            digest[..12].to_owned(),
            super::evidence_ids::record_id(false),
            digest[..40].to_owned(),
            digest[..63].to_owned(),
            format!("{digest}0"),
            format!("G{}", &digest[1..]),
        ] {
            let mut value = identified_private_row(bound, None);
            value["check_fingerprint"] = json!(invalid);
            let (result, task, _) = read(vec![page(vec![value], 0, 0, None)]);
            assert!(
                result.is_err(),
                "a private check needs its full SHA-256 fingerprint"
            );
            assert!(task.indexed_evidence.is_empty());
            assert!(task.criterion_evidence.is_empty());
        }
    }
}
