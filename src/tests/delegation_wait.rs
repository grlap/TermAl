//! Delegation wait and fan-in tests split from `delegations.rs`.
//!
//! This module owns delegation wait scheduling, consumption, parent resume, and
//! restart reconciliation coverage. It deliberately does not own persistence
//! delta, read-only enforcement, or result recovery tests.

use super::delegation_support::{
    boot_on_delegation_root, confirm_parent_wake, finish_delegation_child_with_assistant_text,
    install_delegation_codex_runtime, install_required_review_delegation,
    mark_delegation_as_unstructured_explorer, structured_review_request,
    temp_delegation_state_paths, test_app_state_with_delegation_codex_runtime,
    test_app_state_with_drained_delegation_codex_runtime,
};
use super::mailboxes::mailbox_test_state;
use super::*;

fn test_app_state() -> AppState {
    test_app_state_with_drained_delegation_codex_runtime("delegation-wait-runtime")
}

#[test]
fn explorer_numbered_findings_reach_result_endpoint_and_resume_wake() {
    // Conservative contract: indented sub-bullets and continuation prose under
    // finding #7 are not projected into compact findings, so findingsIncomplete
    // stays true alongside the recovered findings.
    assert_explorer_result_delivery(
        include_str!("fixtures/explorer-numbered-bold-findings.txt"),
        &[
            "Medium", "Medium", "Medium", "Medium", "Medium", "Low", "Note", "Note", "Note",
        ],
        true,
    );
    // Ordinary prose-derived explorer packets cannot certify finding
    // exhaustiveness at compact delivery, even when Findings is `- None`.
    assert_explorer_result_delivery(
        "## Result\nStatus: completed\nSummary: Clean exploration.\nFindings:\n- None\nFiles Inspected:\n- None\nVerdict: **proceed.**",
        &[],
        true,
    );
}

#[test]
fn explorer_middle_dot_findings_reach_result_endpoint_and_resume_wake() {
    // Conservative contract: the provenance fixture includes a trailing
    // `**Details reviewed**` sub-note inside Findings that is not projected
    // into structured findings, so findingsIncomplete stays true alongside all
    // three recovered findings.
    assert_explorer_result_delivery(
        include_str!("fixtures/explorer-middle-dot-findings.txt"),
        &["High", "Medium", "High"],
        true,
    );
    // Recognized structured findings are preserved alongside the fail-closed
    // incomplete marker on ordinary prose-derived explorer packets.
    assert_explorer_result_delivery(
        "## Result\nStatus: completed\nSummary: Two findings.\n### Findings:\n- **High · Reject an invalid device field.**\n- **Medium · Record the exact final spelling.**\n### Files Inspected:\n- None",
        &["High", "Medium"],
        true,
    );
    // Collapsing identical finding tuples reduces the reported count, so the
    // compact result must mark findingsIncomplete == true and direct the reader
    // to the exact original output instead of presenting a complete count.
    assert_explorer_result_delivery(
        "## Result\nStatus: completed\nSummary: Three findings.\n### Findings:\n- **High · Reject an invalid device field.**\n- **High · Reject an invalid device field.**\n- **Medium · Record the exact final spelling.**\n### Files Inspected:\n- None",
        &["High", "Medium"],
        true,
    );
}

#[test]
fn explorer_duplicate_findings_under_distinct_nested_headings_mark_incomplete() {
    for output in [
        "## Result\nStatus: completed\nSummary: Two High findings.\n## Findings\n### Parser\n- **High · Reject invalid input.**\n### Formatter\n- **High · Reject invalid input.**\n## Files Inspected\n- None",
        "## Actionable\n### Parser\n- **High · Reject invalid input.**\n\n## Result\nStatus: completed\nSummary: Two High findings.\n## Findings\n### Formatter\n- **High · Reject invalid input.**\n## Files Inspected\n- None",
        "## Result\nStatus: completed\nSummary: Two High findings.\n## Findings\n### Formatter\n- **High · Reject invalid input.**\n## Commands Run\n- None\n## Actionable\n### Parser\n- **High · Reject invalid input.**\n## Files Inspected\n- None",
    ] {
        let (response, wake) = explorer_result_and_resume_wake(output);
        let compact = serde_json::to_value(&response.result).unwrap();
        assert_eq!(
            response
                .result
                .findings
                .iter()
                .map(|finding| finding.severity.as_str())
                .collect::<Vec<_>>(),
            vec!["High"]
        );
        assert_eq!(compact["findingsIncomplete"].as_bool(), Some(true));
        assert!(!wake.contains("Findings:\n- None"));
        assert!(wake.contains("Findings incomplete"));
        assert!(wake.contains(&response.result.delegation_id));
        assert!(wake.contains("termal_get_session_result"));
    }
}

#[test]
fn explorer_additional_findings_and_bare_colon_bullets_cannot_yield_clean_empty_packet() {
    for output in [
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\n## Additional findings\n- High: Reject malformed headers.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nFiles Inspected:\n- None\n## Additional findings\n- High: Reject malformed headers.",
        "## Additional findings\n- High: Reject malformed headers.\n\n## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n- High: Reject malformed headers.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n- High (src/wire.rs:42): Reject malformed headers.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n- High ( src/wire.rs:42 ): Reject malformed headers.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n- High ( line 42 ): Reject malformed headers.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n- High (legacy/src/wire.rs:42 - Reject malformed headers.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n- High (legacy/src/wire.rs:42 - Reject malformed headers (including empty values).",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n- High `src/x.rs - Reject malformed headers.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n- High `legacy/src/wire.rs:42 - Reject malformed `Host` header.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n- High `src/Integration Tests — Windows.rs:42` - Reject malformed headers.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n- **High.** Reject malformed headers.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n- **High** Reject malformed headers.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n- High severity: Reject malformed headers.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n- High priority: Reject malformed headers.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n- Severity: High — Reject malformed headers.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n1) High: Reject malformed headers.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n- High: 0 byte write truncates the file.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n## Informational and actionable findings\n- **High · Reject malformed headers.**",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n## High: Findings disappear",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n## [High] Priority queue drops jobs",
    ] {
        let (response, wake) = explorer_result_and_resume_wake(output);
        let compact = serde_json::to_value(&response.result).unwrap();
        assert_eq!(
            (
                compact["findingsIncomplete"].as_bool(),
                wake.contains("Findings:\n- None")
            ),
            (Some(true), false),
            "additional findings / bare-colon bullets must never produce a clean empty packet: {wake}"
        );
        assert!(wake.contains("Findings incomplete"));
        assert!(wake.contains(&response.result.delegation_id));
        assert!(wake.contains("termal_get_session_result"));
    }

    // Mixed informational/non-actionable headings inside Findings must never
    // silently drop subsequent findings or clear findingsIncomplete.
    for output in [
        "## Result\nStatus: completed\nSummary: Two findings.\nFindings:\n- High src/a.rs:1 - First issue.\nNon-actionable observations:\n- Low src/b.rs:2 - Second issue.\nFiles Inspected:\n- None",
        "## Result\nStatus: completed\nSummary: Two findings.\n## Findings\n### Parser\n- **High · First issue.**\n### Low and informational findings\n- **Low · Second issue.**\n## Files Inspected\n- None",
    ] {
        assert_explorer_result_delivery(output, &["High", "Low"], true);
    }

    // Explicit zero-count severity breakdown, Note prose, and Low risk prose
    // outside Findings (in Notes) still avoid synthesizing bogus findings while
    // keeping prose-derived compact delivery fail-closed.
    let (clean_response, clean_wake) = explorer_result_and_resume_wake(
        "## Result\nStatus: completed\nSummary: Clean review.\nFindings:\n- None\nNotes:\n- High: 0\n- High severity: 0\n- **High** — 0 findings\n- High (src/wire.rs:42): 0 findings\n- High `src/a — b.rs` — 0 findings\n- Medium: none\n- Low: 0 findings\n- Note: only the parser changed.\n- Low risk: narrow change.\nFiles Inspected:\n- None",
    );
    assert!(clean_response.result.findings.is_empty());
    assert_eq!(clean_response.result.findings_incomplete, Some(true));
    assert!(!clean_wake.contains("Findings:\n- None"));
    assert!(clean_wake.contains("Findings incomplete"));
}

#[test]
fn explorer_inline_finding_on_findings_heading_marks_incomplete() {
    // Inline finding text placed directly on a `Findings:` heading (with or
    // without whitespace before `:`) must never produce a clean empty packet
    // or leave a later structured finding looking complete.
    for empty_body_output in [
        "## Result\nStatus: completed\nSummary: Review finished.\n### Findings: High — Header validation is bypassed\n- None",
        "## Result\nStatus: completed\nSummary: Review finished.\n### Findings : High — Header validation is bypassed\n- None",
    ] {
        let (empty_body_response, empty_body_wake) =
            explorer_result_and_resume_wake(empty_body_output);
        let compact = serde_json::to_value(&empty_body_response.result).unwrap();
        assert_eq!(
            (
                compact["findingsIncomplete"].as_bool(),
                empty_body_wake.contains("Findings:\n- None")
            ),
            (Some(true), false),
            "inline finding on Findings heading with - None body must never yield a clean empty packet: {empty_body_wake}"
        );
        assert!(empty_body_wake.contains("Findings incomplete"));
        assert!(empty_body_wake.contains(&empty_body_response.result.delegation_id));
        assert!(empty_body_wake.contains("termal_get_session_result"));
    }

    for inline_output in [
        "## Result\nStatus: completed\nSummary: Review finished.\n### Findings: High — Header validation is bypassed\n- **Low · Error text is misleading.**",
        "## Result\nStatus: completed\nSummary: Review finished.\n### Findings : High — Header validation is bypassed\n- **Low · Error text is misleading.**",
    ] {
        assert_explorer_result_delivery(inline_output, &["Low"], true);
    }

    // Standard decorated `### Findings: Code Review — 2026-08-02` (with or
    // without whitespace before `:`) still extracts its actionable findings
    // while keeping prose-derived compact delivery fail-closed.
    for clean_output in [
        "## Result\nStatus: completed\nSummary: Review finished.\n### Findings: Code Review — 2026-08-02\n#### Actionable\n- **Low · Error text is misleading.**",
        "## Result\nStatus: completed\nSummary: Review finished.\n### Findings : Code Review — 2026-08-02\n#### Actionable\n- **Low · Error text is misleading.**",
    ] {
        assert_explorer_result_delivery(clean_output, &["Low"], true);
    }
}

#[test]
fn explorer_plus_bullet_finding_outside_findings_cannot_yield_clean_empty_packet() {
    for output in [
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\n### Commands Run\n- `git status`\n### Additional findings\n+ **High · Header validation is bypassed.**",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n+ 1. High: Header validation is bypassed.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n- 1. High: Header validation is bypassed.",
    ] {
        let (response, wake) = explorer_result_and_resume_wake(output);
        let compact = serde_json::to_value(&response.result).unwrap();
        assert_eq!(
            (
                compact["findingsIncomplete"].as_bool(),
                wake.contains("Findings:\n- None")
            ),
            (Some(true), false),
            "plus-bullet / numbered-bullet finding outside Findings must never yield a clean empty packet: {wake}"
        );
        assert!(wake.contains("Findings incomplete"));
        assert!(wake.contains(&response.result.delegation_id));
        assert!(wake.contains("termal_get_session_result"));
    }

    // Explicit zero-count and Note prose using `+ ` bullets still avoid bogus
    // findings while keeping prose-derived compact delivery fail-closed.
    let (clean_response, clean_wake) = explorer_result_and_resume_wake(
        "## Result\nStatus: completed\nSummary: Clean review.\nFindings:\n- None\nNotes:\n+ High: 0 findings\n+ Note: only the parser changed.\nFiles Inspected:\n- None",
    );
    assert!(clean_response.result.findings.is_empty());
    assert_eq!(clean_response.result.findings_incomplete, Some(true));
    assert!(!clean_wake.contains("Findings:\n- None"));
    assert!(clean_wake.contains("Findings incomplete"));
}

#[test]
fn explorer_preamble_subsection_findings_cannot_yield_clean_empty_packet() {
    for output in [
        "## Findings\n\n### Input validation\n- **High · Reject missing headers.**\n\n## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None",
        "Findings:\n\n### Input validation\n- **High · Reject missing headers.**\n\n## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None",
    ] {
        let (response, wake) = explorer_result_and_resume_wake(output);
        let compact = serde_json::to_value(&response.result).unwrap();
        assert_eq!(
            (
                compact["findingsIncomplete"].as_bool(),
                wake.contains("Findings:\n- None")
            ),
            (Some(true), false),
            "preamble subsection findings must never produce a clean empty packet: {wake}"
        );
        assert!(wake.contains("Findings incomplete"));
        assert!(wake.contains(&response.result.delegation_id));
        assert!(wake.contains("termal_get_session_result"));
    }

    // Plain output with nested findings subsections retains the finding
    // directly alongside the fail-closed prose incomplete marker.
    assert_explorer_result_delivery(
        "## Findings\n\n### Input validation\n- **High · Reject missing headers.**",
        &["High"],
        true,
    );
}

#[test]
fn explorer_packet_non_findings_sections_and_heading_depth_boundaries() {
    // Actionable finding placed after `Commands Run:` (Ignored section) or in
    // compact/indented syntax under `Notes:` must still mark the compact packet
    // incomplete rather than reporting no findings.
    for misplaced in [
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nCommands Run:\n- None\n## Actionable\n- **High · Reject missing headers.**",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n- High src/wire.rs:42 - Preserve the original finding.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n  - High src/wire.rs:42 - Preserve the original finding.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n  - High `src/Integration Tests.rs` - Reject invalid headers.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nCommands Run:\n- High `Cargo.toml` - Remove the unsupported patch override.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n- High Cargo.toml - Remove the unsupported patch override.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n- High `Makefile` - Missing release build target.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n- High `.gitignore` - Ignoring tracked build configuration.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n- High `.git-blame-ignore-revs` - Preserve blame for this change.",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n  - **High · Reject missing headers.**",
    ] {
        let (response, wake) = explorer_result_and_resume_wake(misplaced);
        assert_eq!(response.result.findings_incomplete, Some(true));
        assert!(wake.contains("Findings incomplete"));
        assert!(!wake.contains("Findings:\n- None"));
    }

    // Informational section after `Commands Run:` and clean prose in Notes do
    // not synthesize bogus findings while prose-derived delivery stays
    // fail-closed.
    assert_explorer_result_delivery(
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n- Low risk - narrow change.\n- Low compatibility risk on Windows/macOS for this change - rollout is unchanged.\n- Low v1.2 - release note.\n- Low `not a file` - ordinary prose.\n- Note - only the parser changed.\nCommands Run:\n- None\n## Informational\n- **Low · Style nit.**\n  - High src/wire.rs:42 - Informational example.",
        &[],
        true,
    );

    // Same-level sibling `### Resolved issues` / `### Resolved findings` under
    // `### Findings` must exit capture instead of promoting resolved items into
    // actionable findings.
    for sibling_heading in ["### Resolved issues", "### Resolved findings"] {
        let same_level_sibling = format!(
            "## Result\nStatus: completed\nSummary: Review finished.\n### Findings\n- None\n\n{sibling_heading}\n- **High · Reject invalid IDs.** Fixed in this revision."
        );
        let (response, wake) = explorer_result_and_resume_wake(&same_level_sibling);
        assert!(
            response.result.findings.is_empty(),
            "same-level sibling {sibling_heading} under ### Findings must not promote resolved items into findings: {:?}",
            response.result.findings
        );
        assert_eq!(response.result.findings_incomplete, Some(true));
        assert!(wake.contains("Findings incomplete"));
        assert!(!wake.contains("Findings:\n- None"));
    }

    // Deeper subsection `#### Input validation` and pure severity grouping
    // headings like `#### High Severity` or `#### **High** Severity` under
    // `### Findings` still extract their actionable findings while keeping
    // prose-derived compact delivery fail-closed.
    for grouping_heading in [
        "#### Input validation",
        "#### High Severity",
        "#### **High** Severity",
        "#### **High Severity**:",
    ] {
        assert_explorer_result_delivery(
            &format!(
                "## Result\nStatus: completed\nSummary: One finding.\n### Findings\n{grouping_heading}\n- **High · Reject missing headers.**"
            ),
            &["High"],
            true,
        );
    }

    // A nested heading inside `### Findings` that carries a severity token
    // (for example `#### High · ...`) must never be silently discarded; it
    // marks the compact packet incomplete while keeping parsed findings.
    assert_explorer_result_delivery(
        "## Result\nStatus: completed\nSummary: Two findings.\n### Findings\n- Medium - Clarify the error message.\n#### High · Saving an invalid header loses the draft",
        &["Medium"],
        true,
    );

    // Severity-bearing headings outside `### Findings` (outside `Informational`)
    // mark the packet incomplete (including bracket-plus-colon and bold-colon
    // forms), while ordinary hyphenated headings such as
    // `### High-level overview` do not trigger false incompleteness.
    for heading in [
        "#### High · Saving an invalid header loses the draft",
        "#### [High]: Saving an invalid header loses the draft",
        "#### **[High]:** Saving an invalid header loses the draft",
        "#### **High:** Saving an invalid header loses the draft",
    ] {
        assert_explorer_result_delivery(
            &format!(
                "## Result\nStatus: completed\nSummary: Review finished.\n### Findings\n- None\n### Notes\n{heading}"
            ),
            &[],
            true,
        );
    }
    assert_explorer_result_delivery(
        "## Result\nStatus: completed\nSummary: Review finished.\n### Findings\n- None\n### Notes\n#### High-level overview\n- No issues found.",
        &[],
        true,
    );

    // Standard structured review nested under packet `Findings:` still extracts
    // its actionable findings while keeping prose-derived compact delivery
    // fail-closed.
    assert_explorer_result_delivery(
        "## Result\nStatus: completed\nSummary: One actionable finding.\nFindings:\n# Code Review — 2026-08-02\n## Changes Reviewed\n- src/main.rs\n## Actionable\n- **High · Reject missing headers.**\n## Informational\n- None\n## Reviewer Summaries\n- Clean outside the finding above.",
        &["High"],
        true,
    );
}

#[test]
fn explorer_stopped_after_partial_findings_marks_incomplete() {
    let (mut state, wake_rx) = test_app_state_with_delegation_codex_runtime("wait-parent");
    let parent_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_id,
            CreateDelegationRequest {
                prompt: "Explore and report findings.".to_owned(),
                title: Some("Explorer stopped-partial".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .unwrap();
    state
        .create_delegation_wait(
            &parent_id,
            CreateDelegationWaitRequest {
                delegation_ids: vec![created.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Explorer stopped-partial wake".to_owned()),
            },
        )
        .unwrap();
    let writer = super::prompt_delivery::DeliveryWriter::attach(&mut state);
    {
        let mut inner = state.inner.lock().unwrap();
        let child_index = inner
            .find_session_index(&created.delegation.child_session_id)
            .unwrap();
        let partial_id = inner.next_message_id();
        let stop_id = inner.next_message_id();
        let child = inner.session_mut_by_index(child_index).unwrap();
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: partial_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: "## Findings\n- **High · Validate the header.**".to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: stop_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: SESSION_STOPPED_BY_USER_MESSAGE.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        child.session.status = SessionStatus::Idle;
    }
    state
        .refresh_delegation_for_child_session(&created.delegation.child_session_id)
        .unwrap();
    let response = state
        .get_delegation_result(&parent_id, &created.delegation.id)
        .unwrap();
    assert_eq!(response.result.status, DelegationStatus::Failed);
    assert_eq!(response.result.findings_incomplete, Some(true));
    let raw = state
        .get_delegation_result_output(&parent_id, &created.delegation.id, 0, 4096)
        .unwrap();
    assert_eq!(raw.output, "## Findings\n- **High · Validate the header.**");
    assert!(raw.complete);
    assert!(!raw.summary_fallback);
    confirm_parent_wake(&writer, &wake_rx, &parent_id);
    let inner = state.inner.lock().unwrap();
    let parent = inner
        .sessions
        .iter()
        .find(|record| record.session.id == parent_id)
        .unwrap();
    let wake = parent
        .session
        .messages
        .iter()
        .find_map(|message| match message {
            Message::Text {
                author: Author::You,
                text,
                ..
            } if text.contains("Explorer stopped-partial wake") => Some(text),
            _ => None,
        })
        .expect("stopped explorer should wake its waiting parent");
    assert!(wake.contains("Findings incomplete"));
    assert!(!wake.contains("Findings:\n- None"));

    // Contrast: stopped with only the stop marker and no prior assistant output stays complete.
    let state = test_app_state();
    let parent_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_id,
            CreateDelegationRequest {
                prompt: "Explore and report findings.".to_owned(),
                title: Some("Explorer stopped-empty".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .unwrap();
    {
        let mut inner = state.inner.lock().unwrap();
        let child_index = inner
            .find_session_index(&created.delegation.child_session_id)
            .unwrap();
        let stop_id = inner.next_message_id();
        let child = inner.session_mut_by_index(child_index).unwrap();
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: stop_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: SESSION_STOPPED_BY_USER_MESSAGE.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        child.session.status = SessionStatus::Idle;
    }
    state
        .refresh_delegation_for_child_session(&created.delegation.child_session_id)
        .unwrap();
    let response = state
        .get_delegation_result(&parent_id, &created.delegation.id)
        .unwrap();
    assert_eq!(response.result.status, DelegationStatus::Failed);
    assert_eq!(response.result.findings_incomplete, Some(false));
    let persisted = load_state(state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    let saved = persisted
        .delegations
        .iter()
        .find(|record| record.id == created.delegation.id)
        .unwrap();
    assert!(saved.attempt.failed_without_output);
    assert_eq!(
        delegation_result_for_record(saved)
            .unwrap()
            .findings_incomplete,
        Some(false)
    );
    let wire = serde_json::to_value(
        state
            .get_delegation(&parent_id, &created.delegation.id)
            .unwrap(),
    )
    .unwrap();
    assert!(wire["delegation"]["attempt"]["failedWithoutOutput"].is_null());
}

#[test]
fn explorer_idle_failed_packet_with_trailing_chunk_pages_selected_packet_while_error_stays_latest()
{
    let failed_packet = "## Result\nStatus: failed\nSummary: Checks failed.\n### Findings:\n- **High · Preserve failed packet finding.**";
    let trailing_chunk = "Wrapped up failure handoff.";

    // Case 1: Idle child emits an explicit `Status: failed` packet followed by
    // a separate trailing assistant status chunk. Settlement selects the failed
    // packet, marks findingsIncomplete=true, and output paging must recover that
    // selected failed packet rather than returning only the trailing chunk.
    let state = test_app_state();
    let parent_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_id,
            CreateDelegationRequest {
                prompt: "Explore and report findings.".to_owned(),
                title: Some("Explorer idle-failed-trailing".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .unwrap();
    state
        .create_delegation_wait(
            &parent_id,
            CreateDelegationWaitRequest {
                delegation_ids: vec![created.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Explorer idle-failed-trailing wake".to_owned()),
            },
        )
        .unwrap();
    {
        let mut inner = state.inner.lock().unwrap();
        let child_index = inner
            .find_session_index(&created.delegation.child_session_id)
            .unwrap();
        let packet_id = inner.next_message_id();
        let trailing_id = inner.next_message_id();
        let child = inner.session_mut_by_index(child_index).unwrap();
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: packet_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: failed_packet.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: trailing_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: trailing_chunk.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        child.session.status = SessionStatus::Idle;
    }
    state
        .refresh_delegation_for_child_session(&created.delegation.child_session_id)
        .unwrap();
    let response = state
        .get_delegation_result(&parent_id, &created.delegation.id)
        .unwrap();
    assert_eq!(response.result.status, DelegationStatus::Failed);
    assert_eq!(response.result.findings_incomplete, Some(true));
    let raw = state
        .get_delegation_result_output(&parent_id, &created.delegation.id, 0, 4096)
        .unwrap();
    assert_eq!(raw.output, failed_packet);
    assert!(raw.complete);
    assert!(!raw.summary_fallback);

    // Case 2: Error-state child preserves Failed and the terminal error summary
    // while pinning the newest current-turn finding-bearing packet so paging
    // does not hide its High finding behind trailing error text (non-finding
    // and clean-corrected controls stay latest-only in
    // `error_child_with_current_turn_finding_packet_and_trailing_error_pins_packet_while_preserving_error_summary`).
    let state = test_app_state();
    let parent_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_id,
            CreateDelegationRequest {
                prompt: "Explore and report findings.".to_owned(),
                title: Some("Explorer error-latest-only".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .unwrap();
    let error_text = "Runtime crashed before emitting a final packet.";
    {
        let mut inner = state.inner.lock().unwrap();
        let child_index = inner
            .find_session_index(&created.delegation.child_session_id)
            .unwrap();
        let packet_id = inner.next_message_id();
        let error_id = inner.next_message_id();
        let child = inner.session_mut_by_index(child_index).unwrap();
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: packet_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: failed_packet.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: error_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: error_text.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        child.session.status = SessionStatus::Error;
        child.session.preview = "simulated runtime error".to_owned();
    }
    state
        .refresh_delegation_for_child_session(&created.delegation.child_session_id)
        .unwrap();
    let response = state
        .get_delegation_result(&parent_id, &created.delegation.id)
        .unwrap();
    assert_eq!(response.result.status, DelegationStatus::Failed);
    assert_eq!(response.result.summary, "simulated runtime error");
    assert_eq!(response.result.findings_incomplete, Some(true));
    let raw = state
        .get_delegation_result_output(&parent_id, &created.delegation.id, 0, 4096)
        .unwrap();
    assert_eq!(raw.output, failed_packet);
    assert!(raw.complete);
    assert!(!raw.summary_fallback);

    // Case 3: Explicit cancellation after a running child already streamed a
    // `Status: completed` packet must keep the stop-marker boundary and must
    // not return the earlier completed packet as authoritative output.
    let state = test_app_state();
    let parent_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_id,
            CreateDelegationRequest {
                prompt: "Explore and report findings.".to_owned(),
                title: Some("Explorer canceled-after-streamed-packet".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .unwrap();
    let streamed_completed =
        "## Result\nStatus: completed\nSummary: Streamed before cancel.\nFindings:\n- None";
    {
        let mut inner = state.inner.lock().unwrap();
        let child_index = inner
            .find_session_index(&created.delegation.child_session_id)
            .unwrap();
        let streamed_id = inner.next_message_id();
        let stop_id = inner.next_message_id();
        let child = inner.session_mut_by_index(child_index).unwrap();
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: streamed_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: streamed_completed.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: stop_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: SESSION_STOPPED_BY_USER_MESSAGE.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        let delegation_index = inner
            .delegations
            .iter()
            .position(|record| record.id == created.delegation.id)
            .unwrap();
        mark_delegation_canceled_locked(&mut inner, delegation_index, None);
    }
    let response = state
        .get_delegation_result(&parent_id, &created.delegation.id)
        .unwrap();
    assert_eq!(response.result.status, DelegationStatus::Canceled);
    let raw = state
        .get_delegation_result_output(&parent_id, &created.delegation.id, 0, 4096)
        .unwrap();
    assert_eq!(raw.output, SESSION_STOPPED_BY_USER_MESSAGE);
    assert!(raw.complete);
    assert!(!raw.summary_fallback);

    // Case 4: Lost-runtime (`Active` with `SessionRuntime::None`) child with an
    // earlier `Status: failed` packet followed by a trailing assistant
    // diagnostic selects that failed packet for settlement and must pin its
    // message ID so full-output paging returns the exact original packet whose
    // findings were dropped.
    let state = test_app_state();
    let parent_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_id,
            CreateDelegationRequest {
                prompt: "Explore and report findings.".to_owned(),
                title: Some("Explorer lost-runtime-failed-packet".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .unwrap();
    let newer_diagnostic = "Process exited unexpectedly after writing partial diagnostics.";
    {
        let mut inner = state.inner.lock().unwrap();
        let child_index = inner
            .find_session_index(&created.delegation.child_session_id)
            .unwrap();
        let packet_id = inner.next_message_id();
        let diag_id = inner.next_message_id();
        let child = inner.session_mut_by_index(child_index).unwrap();
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: packet_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: failed_packet.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: diag_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: newer_diagnostic.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        child.session.status = SessionStatus::Active;
        child.runtime = SessionRuntime::None;
    }
    state
        .refresh_delegation_for_child_session(&created.delegation.child_session_id)
        .unwrap();
    let response = state
        .get_delegation_result(&parent_id, &created.delegation.id)
        .unwrap();
    assert_eq!(response.result.status, DelegationStatus::Failed);
    assert_eq!(response.result.findings_incomplete, Some(true));
    let raw = state
        .get_delegation_result_output(&parent_id, &created.delegation.id, 0, 4096)
        .unwrap();
    assert_eq!(raw.output, failed_packet);
    assert!(raw.complete);
    assert!(!raw.summary_fallback);

    // Case 5: Lost-runtime (`Active` with `SessionRuntime::None`) child with
    // plain findings prose followed by a user-stop marker pins the non-stop
    // prose so full-output paging does not return only the bare stop marker.
    let state = test_app_state();
    let parent_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_id,
            CreateDelegationRequest {
                prompt: "Explore and report findings.".to_owned(),
                title: Some("Explorer lost-runtime-stop-marker".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .unwrap();
    let partial_prose = "## Findings\n- **High · Validate the header before persisting.**";
    {
        let mut inner = state.inner.lock().unwrap();
        let child_index = inner
            .find_session_index(&created.delegation.child_session_id)
            .unwrap();
        let prose_id = inner.next_message_id();
        let stop_id = inner.next_message_id();
        let child = inner.session_mut_by_index(child_index).unwrap();
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: prose_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: partial_prose.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: stop_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: SESSION_STOPPED_BY_USER_MESSAGE.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        child.session.status = SessionStatus::Active;
        child.runtime = SessionRuntime::None;
    }
    state
        .refresh_delegation_for_child_session(&created.delegation.child_session_id)
        .unwrap();
    let response = state
        .get_delegation_result(&parent_id, &created.delegation.id)
        .unwrap();
    assert_eq!(response.result.status, DelegationStatus::Failed);
    assert_eq!(response.result.findings_incomplete, Some(true));
    let raw = state
        .get_delegation_result_output(&parent_id, &created.delegation.id, 0, 4096)
        .unwrap();
    assert_eq!(raw.output, partial_prose);
    assert!(raw.complete);
    assert!(!raw.summary_fallback);
}

#[test]
fn explorer_runtime_error_and_missing_runtime_after_plain_findings_mark_incomplete() {
    for (label, session_status, clear_runtime) in [
        ("runtime-error", SessionStatus::Error, false),
        ("missing-runtime", SessionStatus::Active, true),
    ] {
        let (mut state, wake_rx) = test_app_state_with_delegation_codex_runtime("wait-parent");
        let parent_id = test_session_id(&state, Agent::Codex);
        let created = state
            .create_read_only_delegation(
                &parent_id,
                CreateDelegationRequest {
                    prompt: "Explore and report findings.".to_owned(),
                    title: Some(format!("Explorer {label}")),
                    cwd: None,
                    agent: Some(Agent::Codex),
                    model: None,
                    mode: Some(DelegationMode::Explorer),
                    write_policy: Some(DelegationWritePolicy::ReadOnly),
                },
            )
            .unwrap();
        state
            .create_delegation_wait(
                &parent_id,
                CreateDelegationWaitRequest {
                    delegation_ids: vec![created.delegation.id.clone()],
                    mode: DelegationWaitMode::All,
                    title: Some(format!("Explorer {label} wake")),
                },
            )
            .unwrap();
        let writer = super::prompt_delivery::DeliveryWriter::attach(&mut state);
        let output = "## Findings\n- **High · Validate the header.**";
        {
            let mut inner = state.inner.lock().unwrap();
            let child_index = inner
                .find_session_index(&created.delegation.child_session_id)
                .unwrap();
            let message_id = inner.next_message_id();
            let child = inner.session_mut_by_index(child_index).unwrap();
            push_message_on_record(
                child,
                Message::Text {
                    attachments: Vec::new(),
                    id: message_id,
                    timestamp: stamp_now(),
                    author: Author::Assistant,
                    text: output.to_owned(),
                    expanded_text: None,
                    source: None,
                },
            );
            child.session.status = session_status;
            child.session.preview = format!("simulated {label}");
            if clear_runtime {
                child.runtime = SessionRuntime::None;
            }
        }
        state
            .refresh_delegation_for_child_session(&created.delegation.child_session_id)
            .unwrap();
        let response = state
            .get_delegation_result(&parent_id, &created.delegation.id)
            .unwrap();
        assert_eq!(response.result.status, DelegationStatus::Failed);
        assert_eq!(
            response.result.findings_incomplete,
            Some(true),
            "{label} with unaccounted assistant findings must be marked incomplete"
        );
        let raw = state
            .get_delegation_result_output(&parent_id, &created.delegation.id, 0, 8192)
            .unwrap();
        assert_eq!(raw.output, output);
        assert!(!raw.summary_fallback);
        confirm_parent_wake(&writer, &wake_rx, &parent_id);
        let inner = state.inner.lock().unwrap();
        let parent = inner
            .sessions
            .iter()
            .find(|record| record.session.id == parent_id)
            .unwrap();
        let wake = parent
            .session
            .messages
            .iter()
            .find_map(|message| match message {
                Message::Text {
                    author: Author::You,
                    text,
                    ..
                } if text.contains(&format!("Explorer {label} wake")) => Some(text),
                _ => None,
            })
            .expect("the failed explorer should wake its waiting parent");
        assert!(wake.contains("Findings incomplete"));
        assert!(!wake.contains("Findings:\n- None"));
    }

    // Contrast: a runtime error before any current-turn assistant output stays complete.
    let state = test_app_state();
    let parent_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_id,
            CreateDelegationRequest {
                prompt: "Explore and report findings.".to_owned(),
                title: Some("Explorer empty-error".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .unwrap();
    {
        let mut inner = state.inner.lock().unwrap();
        let child_index = inner
            .find_session_index(&created.delegation.child_session_id)
            .unwrap();
        let child = &mut inner.sessions[child_index];
        child.session.status = SessionStatus::Error;
        child.session.preview = "failed before output".to_owned();
    }
    state
        .refresh_delegation_for_child_session(&created.delegation.child_session_id)
        .unwrap();
    let response = state
        .get_delegation_result(&parent_id, &created.delegation.id)
        .unwrap();
    assert_eq!(response.result.status, DelegationStatus::Failed);
    assert_eq!(response.result.findings_incomplete, Some(false));
    let persisted = load_state(state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    let saved = persisted
        .delegations
        .iter()
        .find(|record| record.id == created.delegation.id)
        .unwrap();
    assert!(saved.attempt.failed_without_output);
    assert_eq!(
        delegation_result_for_record(saved)
            .unwrap()
            .findings_incomplete,
        Some(false)
    );
    let wire = serde_json::to_value(
        state
            .get_delegation(&parent_id, &created.delegation.id)
            .unwrap(),
    )
    .unwrap();
    assert!(wire["delegation"]["attempt"]["failedWithoutOutput"].is_null());
}

#[test]
fn delegation_wait_fan_in_incomplete_worker_with_unavailable_transcript_explains_summary_fallback()
{
    let record: DelegationRecord = serde_json::from_value(json!({
        "id": "delegation-worker-legacy", "parentSessionId": "parent", "childSessionId": "child-worker",
        "mode": "worker", "status": "completed", "title": "Worker", "prompt": "Implement",
        "cwd": "/repo", "agent": "Codex", "writePolicy": {"kind": "isolatedWorktree", "ownedPaths": ["src/worker.rs"]}, "createdAt": "now",
        "result": {
            "delegationId": "delegation-worker-legacy",
            "childSessionId": "child-worker",
            "status": "completed",
            "summary": "Worker summary only.",
            "workerOutputUnavailable": true
        }
    }))
    .unwrap();
    let normalized = delegation_result_for_record(&record).unwrap();
    assert_eq!(normalized.findings_incomplete, Some(true));
    let prompt = delegation_wait_result_section(&record);
    assert!(prompt.contains("Findings incomplete."));
    assert!(prompt.contains("summary fallback"));
    assert!(prompt.contains("`child-worker`"));
    assert!(!prompt.contains("Findings:\n- None"));
    assert!(prompt.contains("Retrieve lists with `termal_get_session_result`"));
    assert!(
        !prompt.contains("For full output"),
        "unavailable worker transcripts must not promise full output in the fan-in header: {prompt}"
    );
    assert!(
        !prompt.contains("Read the original with `termal_get_session_result`"),
        "unavailable worker transcripts must not promise full original output via paging: {prompt}"
    );
}

#[test]
fn explorer_unparsed_findings_are_explicitly_incomplete() {
    let output = "## Result\nStatus: completed\nSummary: Design issues remain.\n### Findings:\n- *Priority medium* | Missing validation of the file header.";
    let (response, wake) = explorer_result_and_resume_wake(output);
    let compact = serde_json::to_value(&response.result).unwrap();
    assert_eq!(
        (
            compact["findingsIncomplete"].as_bool(),
            wake.contains("Findings:\n- None")
        ),
        (Some(true), false),
        "unparsed findings must be explicit in the compact packet and fan-in: {wake}"
    );
    assert!(wake.contains("Findings incomplete"));
    assert!(wake.contains(&response.result.delegation_id));
    assert!(wake.contains("termal_get_session_result"));
    assert!(wake.contains("\"outputOffset\":0"));

    let mixed = format!("{output}\n- **High · Preserve the finding that was parsed.**");
    let (response, wake) = explorer_result_and_resume_wake(&mixed);
    assert_eq!(response.result.findings_incomplete, Some(true));
    let [finding] = response.result.findings.as_slice() else {
        panic!("expected one parsed finding alongside the incomplete marker");
    };
    assert_eq!(finding.severity, "High");
    assert!(wake.contains("Findings incomplete"));
    assert!(wake.contains(&format_delegation_finding(finding)));

    let failed = mixed.replace("Status: completed", "Status: failed");
    let (response, wake) = explorer_result_and_resume_wake(&failed);
    assert_eq!(response.result.status, DelegationStatus::Failed);
    assert_eq!(response.result.findings_incomplete, Some(true));
    let [failed_finding] = response.result.findings.as_slice() else {
        panic!("expected one parsed finding preserved on explicit Status: failed packet");
    };
    assert_eq!(failed_finding.severity, "High");
    assert!(wake.contains("Findings incomplete"));
    assert!(wake.contains(&format_delegation_finding(failed_finding)));
    assert!(!wake.contains("Findings:\n- None"));
}

#[test]
fn explorer_prose_results_mark_incomplete_even_with_valid_findings_while_structured_reviewer_stays_complete()
 {
    // Case 1: Completed explorer packet with a valid Low bullet in Findings and
    // a separate High finding written in plain prose past the 8,000-char
    // Summary compaction cap. Compact delivery must preserve the recognized Low
    // bullet, mark findingsIncomplete=true, direct the reader to the exact
    // original delegation result, and allow paging to recover the truncated
    // High prose.
    let long_summary_prefix = "Checked parser and lifecycle paths. ".repeat(230);
    assert!(long_summary_prefix.chars().count() > MAX_DELEGATION_RESULT_SUMMARY_CHARS);
    let hidden_high_tail =
        "High finding: missing header authentication allows bypassing access control.";
    let long_summary_output = format!(
        "## Result\nStatus: completed\nSummary: {long_summary_prefix}{hidden_high_tail}\nFindings:\n- **Low · Minor wording nit in error message.**\nFiles Inspected:\n- None"
    );
    let (mut state, wake_rx) = test_app_state_with_delegation_codex_runtime("wait-parent");
    let parent_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_id,
            CreateDelegationRequest {
                prompt: "Explore and report findings.".to_owned(),
                title: Some("Explorer summary truncation delivery".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .unwrap();
    state
        .create_delegation_wait(
            &parent_id,
            CreateDelegationWaitRequest {
                delegation_ids: vec![created.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Explorer summary truncation wake".to_owned()),
            },
        )
        .unwrap();
    let writer = super::prompt_delivery::DeliveryWriter::attach(&mut state);
    finish_delegation_child_with_assistant_text(
        &state,
        &created.delegation.child_session_id,
        &long_summary_output,
    );
    state
        .refresh_delegation_for_child_session(&created.delegation.child_session_id)
        .unwrap();
    let response = state
        .get_delegation_result(&parent_id, &created.delegation.id)
        .unwrap();
    let compact = serde_json::to_value(&response.result).unwrap();
    assert_eq!(compact["findingsIncomplete"].as_bool(), Some(true));
    assert!(!response.result.summary.contains(hidden_high_tail));
    assert_eq!(response.result.findings.len(), 1);
    assert_eq!(response.result.findings[0].severity, "Low");
    let wake = {
        confirm_parent_wake(&writer, &wake_rx, &parent_id);
        let inner = state.inner.lock().unwrap();
        let parent = inner
            .sessions
            .iter()
            .find(|record| record.session.id == parent_id)
            .unwrap();
        parent
            .session
            .messages
            .iter()
            .find_map(|message| match message {
                Message::Text {
                    author: Author::You,
                    text,
                    ..
                } if text.contains("Explorer summary truncation wake") => Some(text.clone()),
                _ => None,
            })
            .expect("the terminal explorer should wake its waiting parent")
    };
    assert!(wake.contains("Findings incomplete"));
    assert!(wake.contains(&created.delegation.id));
    assert!(wake.contains("termal_get_session_result"));
    assert!(wake.contains("\"outputOffset\":0"));
    assert!(wake.contains(&format_delegation_finding(&response.result.findings[0])));
    assert!(!wake.contains("Findings:\n- None"));
    let mut recovered = String::new();
    let mut offset = 0usize;
    loop {
        let page = state
            .get_delegation_result_output(&parent_id, &created.delegation.id, offset, 4096)
            .unwrap();
        assert!(!page.summary_fallback);
        recovered.push_str(&page.output);
        if page.complete {
            break;
        }
        offset = page.next_offset_bytes.expect("incomplete page has offset");
    }
    assert_eq!(recovered, long_summary_output);
    assert!(recovered.contains(hidden_high_tail));

    // Case 2: Plain prose in Notes without any severity keyword must still mark
    // the compact prose result incomplete (both with `- None` and with a valid
    // Low bullet) and never render `Findings:\n- None`.
    for prose_output in [
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- None\nNotes:\n- Authentication check is bypassed when the header is omitted.\nFiles Inspected:\n- None",
        "## Result\nStatus: completed\nSummary: Review finished.\nFindings:\n- **Low · Minor wording nit in error message.**\nNotes:\n- Authentication check is bypassed when the header is omitted.\nFiles Inspected:\n- None",
    ] {
        let (prose_response, prose_wake) = explorer_result_and_resume_wake(prose_output);
        let prose_compact = serde_json::to_value(&prose_response.result).unwrap();
        assert_eq!(prose_compact["findingsIncomplete"].as_bool(), Some(true));
        assert!(prose_wake.contains("Findings incomplete"));
        assert!(prose_wake.contains(&prose_response.result.delegation_id));
        assert!(prose_wake.contains("termal_get_session_result"));
        assert!(prose_wake.contains("\"outputOffset\":0"));
        assert!(!prose_wake.contains("Findings:\n- None"));
    }

    // Case 3: Persisted completed Explorer/Worker records saved earlier with
    // `findingsIncomplete: false` still normalize fail-closed at compact
    // retrieval and fan-in without rewriting stored history.
    let persisted_explorer: DelegationRecord = serde_json::from_value(json!({
        "id": "delegation-explorer-persisted",
        "parentSessionId": "parent",
        "childSessionId": "child-explorer",
        "mode": "explorer",
        "status": "completed",
        "title": "Explorer",
        "prompt": "Explore",
        "cwd": "/repo",
        "agent": "Codex",
        "writePolicy": {"kind": "readOnly"},
        "createdAt": "now",
        "result": {
            "delegationId": "delegation-explorer-persisted",
            "childSessionId": "child-explorer",
            "status": "completed",
            "summary": "Clean exploration.",
            "findings": [],
            "findingsIncomplete": false,
            "changedFiles": [],
            "filesInspected": [],
            "commandsRun": [],
            "notes": []
        }
    }))
    .unwrap();
    let normalized = delegation_result_for_record(&persisted_explorer).unwrap();
    assert_eq!(normalized.findings_incomplete, Some(true));
    let section = delegation_wait_result_section(&persisted_explorer);
    assert!(section.contains("Findings incomplete."));
    assert!(section.contains("delegation-explorer-persisted"));
    assert!(section.contains("termal_get_session_result"));
    assert!(!section.contains("Findings:\n- None"));

    let persisted_unavailable_worker: DelegationRecord = serde_json::from_value(json!({
        "id": "delegation-worker-persisted-unavailable",
        "parentSessionId": "parent",
        "childSessionId": "child-worker-unavailable",
        "mode": "worker",
        "status": "completed",
        "title": "Worker",
        "prompt": "Implement",
        "cwd": "/repo",
        "agent": "Codex",
        "writePolicy": {"kind": "isolatedWorktree", "ownedPaths": ["src/worker.rs"]},
        "createdAt": "now",
        "result": {
            "delegationId": "delegation-worker-persisted-unavailable",
            "childSessionId": "child-worker-unavailable",
            "status": "completed",
            "summary": "Worker completed.",
            "findings": [
                {
                    "severity": "Low",
                    "message": "Unattributed legacy worker finding."
                }
            ],
            "findingsIncomplete": false,
            "workerOutputUnavailable": true,
            "changedFiles": [],
            "filesInspected": [],
            "commandsRun": [],
            "notes": []
        }
    }))
    .unwrap();
    let normalized_worker = delegation_result_for_record(&persisted_unavailable_worker).unwrap();
    assert_eq!(normalized_worker.findings_incomplete, Some(true));
    assert!(
        normalized_worker.findings.is_empty(),
        "persisted Worker with workerOutputUnavailable=true must suppress unattributed findings"
    );
    let worker_section = delegation_wait_result_section(&persisted_unavailable_worker);
    assert!(worker_section.contains("Findings incomplete."));
    assert!(worker_section.contains("summary fallback"));
    assert!(worker_section.contains("`child-worker-unavailable`"));
    assert!(!worker_section.contains("Unattributed legacy worker finding."));
    assert!(!worker_section.contains("Findings:\n- None"));

    // Legacy persisted Failed Explorer record without recorded no-output
    // provenance (e.g. an Error-path `Status: failed` prose packet saved by an
    // older binary with `findingsIncomplete: false`) must also normalize
    // fail-closed across compact retrieval, wire, and fan-in.
    let persisted_legacy_failed: DelegationRecord = serde_json::from_value(json!({
        "id": "delegation-explorer-legacy-failed",
        "parentSessionId": "parent",
        "childSessionId": "child-explorer-failed",
        "mode": "explorer",
        "status": "failed",
        "title": "Explorer",
        "prompt": "Explore",
        "cwd": "/repo",
        "agent": "Codex",
        "writePolicy": {"kind": "readOnly"},
        "createdAt": "now",
        "result": {
            "delegationId": "delegation-explorer-legacy-failed",
            "childSessionId": "child-explorer-failed",
            "status": "failed",
            "summary": "Interrupted.",
            "findings": [],
            "findingsIncomplete": false,
            "changedFiles": [],
            "filesInspected": [],
            "commandsRun": [],
            "notes": []
        }
    }))
    .unwrap();
    let normalized_failed = delegation_result_for_record(&persisted_legacy_failed).unwrap();
    assert_eq!(normalized_failed.findings_incomplete, Some(true));
    let failed_section = delegation_wait_result_section(&persisted_legacy_failed);
    assert!(failed_section.contains("Findings incomplete."));
    assert!(failed_section.contains("delegation-explorer-legacy-failed"));
    assert!(!failed_section.contains("Findings:\n- None"));

    // Plain synthesis without `## Result` that contains a literal
    // `Findings:\n- None` block (with LF or bare CR line breaks) must quote
    // child prose in the fan-in wake so it never renders a host-looking
    // `Findings:\n- None` section alongside the incomplete marker, while paged
    // output preserves the raw original text.
    for plain_spoof_output in [
        "Checked the parser.\n\nFindings:\n- None",
        "Checked the parser.\r\rFindings:\r- None",
    ] {
        let (plain_response, plain_wake) = explorer_result_and_resume_wake(plain_spoof_output);
        assert_eq!(plain_response.result.findings_incomplete, Some(true));
        assert!(plain_wake.contains("> Checked the parser.\n>\n> Findings:\n> - None"));
        assert!(plain_wake.contains("Findings incomplete."));
        assert!(!plain_wake.contains("Findings:\n- None"));
        assert!(!plain_wake.contains('\r'));
    }

    // Removing a still-active Explorer child session after it emitted partial
    // assistant prose must inspect resident output before removal and fail
    // closed (not certify `failed_without_output`).
    let (mut removal_state, removal_rx) =
        test_app_state_with_delegation_codex_runtime("removal-parent");
    let removal_parent = test_session_id(&removal_state, Agent::Codex);
    let removal_created = removal_state
        .create_read_only_delegation(
            &removal_parent,
            CreateDelegationRequest {
                prompt: "Explore and report findings.".to_owned(),
                title: Some("Explorer removed after partial prose".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .unwrap();
    removal_state
        .create_delegation_wait(
            &removal_parent,
            CreateDelegationWaitRequest {
                delegation_ids: vec![removal_created.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Explorer removed after partial prose wake".to_owned()),
            },
        )
        .unwrap();
    let removal_writer = super::prompt_delivery::DeliveryWriter::attach(&mut removal_state);
    {
        let mut inner = removal_state.inner.lock().unwrap();
        let child_index = inner
            .find_session_index(&removal_created.delegation.child_session_id)
            .unwrap();
        let msg_id = inner.next_message_id();
        push_message_on_record(
            &mut inner.sessions[child_index],
            Message::Text {
                id: msg_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: "Partial High finding emitted before child session removal.".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source: None,
            },
        );
    }
    removal_state
        .kill_session(&removal_created.delegation.child_session_id)
        .unwrap();
    let removal_response = removal_state
        .get_delegation_result(&removal_parent, &removal_created.delegation.id)
        .unwrap();
    assert_eq!(removal_response.result.status, DelegationStatus::Failed);
    assert_eq!(removal_response.result.findings_incomplete, Some(true));
    let removal_page = removal_state
        .get_delegation_result_output(&removal_parent, &removal_created.delegation.id, 0, 4096)
        .unwrap();
    assert!(removal_page.summary_fallback);
    let removal_wire = serde_json::to_value(
        removal_state
            .get_delegation(&removal_parent, &removal_created.delegation.id)
            .unwrap(),
    )
    .unwrap();
    assert!(removal_wire["delegation"]["attempt"]["originalOutputUnavailable"].is_null());
    confirm_parent_wake(&removal_writer, &removal_rx, &removal_parent);
    let removal_wake = {
        let inner = removal_state.inner.lock().unwrap();
        let parent = inner
            .sessions
            .iter()
            .find(|record| record.session.id == removal_parent)
            .unwrap();
        parent
            .session
            .messages
            .iter()
            .find_map(|message| match message {
                Message::Text {
                    author: Author::You,
                    text,
                    ..
                } if text.contains("Explorer removed after partial prose wake") => {
                    Some(text.clone())
                }
                _ => None,
            })
            .expect("removing child session should wake waiting parent")
    };
    assert!(removal_wake.contains("Findings incomplete."));
    assert!(removal_wake.contains("summary fallback"));
    assert!(removal_wake.contains(&removal_created.delegation.child_session_id));
    assert!(!removal_wake.contains("Read the original with `termal_get_session_result`"));
    assert!(!removal_wake.contains("For full output"));
    assert!(!removal_wake.contains("Findings:\n- None"));

    // A clipped 64-message resident tail whose current-turn prompt and partial
    // assistant finding were evicted must fail closed (never certify no-output)
    // on lifecycle failure (lost runtime / error / removal).
    let clipped_state = test_app_state();
    let clipped_parent = test_session_id(&clipped_state, Agent::Codex);
    let clipped_created = clipped_state
        .create_read_only_delegation(
            &clipped_parent,
            CreateDelegationRequest {
                prompt: "Explore and report findings.".to_owned(),
                title: Some("Explorer clipped resident tail".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .unwrap();
    {
        let mut inner = clipped_state.inner.lock().unwrap();
        let child_index = inner
            .find_session_index(&clipped_created.delegation.child_session_id)
            .unwrap();
        let msg_id = inner.next_message_id();
        push_message_on_record(
            &mut inner.sessions[child_index],
            Message::Text {
                id: msg_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: "High finding before 64 tool commands evicted the prompt.".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source: None,
            },
        );
        for index in 0..SESSION_IN_MEMORY_MESSAGE_LIMIT {
            let cmd_id = inner.next_message_id();
            push_message_on_record(
                &mut inner.sessions[child_index],
                Message::Command {
                    id: cmd_id,
                    timestamp: stamp_now(),
                    author: Author::Assistant,
                    command: format!("rg pattern-{index}"),
                    command_language: Some("shell".to_owned()),
                    output: String::new(),
                    output_language: Some("text".to_owned()),
                    status: CommandStatus::Success,
                },
            );
        }
        trim_retained_session_messages(
            &mut inner.sessions[child_index],
            SESSION_IN_MEMORY_MESSAGE_LIMIT,
        );
        assert!(inner.sessions[child_index].message_start_index > 0);
        inner.sessions[child_index].session.status = SessionStatus::Error;
        inner.sessions[child_index].session.preview = "errored after clipped tail".to_owned();
    }
    clipped_state
        .refresh_delegation_for_child_session(&clipped_created.delegation.child_session_id)
        .unwrap();
    let clipped_response = clipped_state
        .get_delegation_result(&clipped_parent, &clipped_created.delegation.id)
        .unwrap();
    assert_eq!(clipped_response.result.status, DelegationStatus::Failed);
    assert_eq!(clipped_response.result.findings_incomplete, Some(true));
    let clipped_section = {
        let inner = clipped_state.inner.lock().unwrap();
        let record = inner
            .delegations
            .iter()
            .find(|record| record.id == clipped_created.delegation.id)
            .unwrap();
        assert!(!record.attempt.failed_without_output);
        delegation_wait_result_section(record)
    };
    assert!(clipped_section.contains("Findings incomplete."));
    assert!(!clipped_section.contains("Findings:\n- None"));

    // Removing a still-active Evaluator after diagnostic prose preserves the
    // existing Evaluator failure presentation (no ordinary findings-incomplete
    // warning added by Explorer/Worker failure provenance).
    let eval_state = test_app_state();
    let eval_parent = test_session_id(&eval_state, Agent::Codex);
    let eval_created = eval_state
        .create_read_only_delegation(
            &eval_parent,
            CreateDelegationRequest {
                prompt: "Evaluate acceptance.".to_owned(),
                title: Some("Evaluator removed after diagnostic prose".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .unwrap();
    {
        let mut inner = eval_state.inner.lock().unwrap();
        let delegation_index = inner
            .find_delegation_index(&eval_created.delegation.id)
            .unwrap();
        inner.delegations[delegation_index].mode = DelegationMode::Evaluator;
        let child_index = inner
            .find_session_index(&eval_created.delegation.child_session_id)
            .unwrap();
        let msg_id = inner.next_message_id();
        push_message_on_record(
            &mut inner.sessions[child_index],
            Message::Text {
                id: msg_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: "Diagnostic evaluator notes before removal.".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source: None,
            },
        );
    }
    eval_state
        .kill_session(&eval_created.delegation.child_session_id)
        .unwrap();
    let eval_response = eval_state
        .get_delegation_result(&eval_parent, &eval_created.delegation.id)
        .unwrap();
    assert_eq!(eval_response.result.status, DelegationStatus::Failed);
    assert_eq!(eval_response.result.findings_incomplete, Some(false));
    let eval_section = {
        let inner = eval_state.inner.lock().unwrap();
        let record = inner
            .delegations
            .iter()
            .find(|record| record.id == eval_created.delegation.id)
            .unwrap();
        delegation_wait_result_section(record)
    };
    assert!(!eval_section.contains("Findings incomplete"));

    // Case 4: Validated structured Reviewer control stays complete when it
    // submits zero findings: no `findingsIncomplete` flag, clean `Findings:\n- None`.
    let (review_state, _sender, review_parent) = mailbox_test_state();
    let (review_id, review_child) =
        install_required_review_delegation(&review_state, &review_parent);
    let mut clean_review = structured_review_request();
    clean_review.summary = "Clean review.".to_owned();
    clean_review.findings.clear();
    review_state
        .submit_delegation_review_result(&review_child, clean_review)
        .unwrap();
    finish_delegation_child_with_assistant_text(&review_state, &review_child, "Review complete.");
    review_state
        .refresh_delegation_for_child_session(&review_child)
        .unwrap();
    let review_response = review_state
        .get_delegation_result(&review_parent, &review_id)
        .unwrap();
    assert_eq!(review_response.result.status, DelegationStatus::Completed);
    assert_eq!(review_response.result.findings_incomplete, None);
    assert!(review_response.result.findings.is_empty());
    let review_section = {
        let inner = review_state.inner.lock().unwrap();
        let record = inner
            .delegations
            .iter()
            .find(|record| record.id == review_id)
            .unwrap();
        delegation_wait_result_section(record)
    };
    assert!(review_section.contains("Findings:\n- None"));
    assert!(!review_section.contains("Findings incomplete"));
}

#[test]
fn completed_explorer_removed_before_all_wait_fan_in_reports_unavailable_original_instead_of_dead_locator()
 {
    let (mut state, wake_rx) = test_app_state_with_delegation_codex_runtime("wait-parent");
    let parent_id = test_session_id(&state, Agent::Codex);
    let hidden_high_tail = "High - Tail finding past the summary cutoff.";
    let long_summary_output = format!(
        "## Result\n\nStatus: completed\n\nSummary:\n{} {hidden_high_tail}\n\nFindings:\n- **Low · Visible low finding before truncation.**\n\nChanged files:\n- None",
        "Context line for truncated explorer summary. ".repeat(220)
    );
    let second_output = "## Result\n\nStatus: completed\n\nSummary:\nSecond explorer finished with live transcript intact.\n\nFindings:\n- **Low · Live sibling finding.**\n\nChanged files:\n- None";

    let first = state
        .create_read_only_delegation(
            &parent_id,
            CreateDelegationRequest {
                prompt: "Inspect module A.".to_owned(),
                title: Some("Removed completed explorer".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .unwrap();
    let second = state
        .create_read_only_delegation(
            &parent_id,
            CreateDelegationRequest {
                prompt: "Inspect module B.".to_owned(),
                title: Some("Live sibling explorer".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .unwrap();
    state
        .create_delegation_wait(
            &parent_id,
            CreateDelegationWaitRequest {
                delegation_ids: vec![first.delegation.id.clone(), second.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("All-mode fan-in after completed child removal".to_owned()),
            },
        )
        .unwrap();
    let writer = super::prompt_delivery::DeliveryWriter::attach(&mut state);

    // First child completes while second child keeps the all-mode wait pending.
    finish_delegation_child_with_assistant_text(
        &state,
        &first.delegation.child_session_id,
        &long_summary_output,
    );
    state
        .refresh_delegation_for_child_session(&first.delegation.child_session_id)
        .unwrap();
    let first_before_kill = state
        .get_delegation_result(&parent_id, &first.delegation.id)
        .unwrap();
    assert_eq!(first_before_kill.result.status, DelegationStatus::Completed);
    assert_eq!(first_before_kill.result.findings_incomplete, Some(true));
    assert_eq!(first_before_kill.result.original_output_unavailable, None);
    assert!(
        serde_json::to_value(&first_before_kill).unwrap()["result"]["originalOutputUnavailable"]
            .is_null(),
        "live available explorer must omit originalOutputUnavailable"
    );
    assert!(!first_before_kill.result.summary.contains(hidden_high_tail));

    // Capture persistence watermark before removing the completed child so we
    // verify the terminal availability flag marks the delegation row dirty.
    let pre_kill_watermark = {
        let mut inner = state.inner.lock().unwrap();
        inner.collect_persist_delta(0).watermark
    };

    // Deliberately remove the completed first child before the second child finishes.
    state
        .kill_session(&first.delegation.child_session_id)
        .unwrap();
    {
        let mut inner = state.inner.lock().unwrap();
        let delta = inner.collect_persist_delta(pre_kill_watermark);
        let changed = delta
            .changed_delegations
            .as_deref()
            .expect("terminal child removal should mark the delegation dirty");
        let saved = changed
            .iter()
            .find(|record| record.id == first.delegation.id)
            .expect("removed child's terminal delegation should be included in persist delta");
        assert!(saved.attempt.original_output_unavailable);
    }
    let first_page = state
        .get_delegation_result_output(&parent_id, &first.delegation.id, 0, 4096)
        .unwrap();
    assert!(
        first_page.summary_fallback,
        "output endpoint falls back to clipped summary after child removal"
    );
    assert!(!first_page.output.contains(hidden_high_tail));
    let first_after_kill = serde_json::to_value(
        state
            .get_delegation_result(&parent_id, &first.delegation.id)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        first_after_kill["result"]["findingsIncomplete"].as_bool(),
        Some(true)
    );
    assert_eq!(
        first_after_kill["result"]["originalOutputUnavailable"].as_bool(),
        Some(true),
        "compact result JSON must explicitly report originalOutputUnavailable: true after child deletion"
    );
    let first_wire = serde_json::to_value(
        state
            .get_delegation(&parent_id, &first.delegation.id)
            .unwrap(),
    )
    .unwrap();
    assert!(
        first_wire["delegation"]["attempt"]["originalOutputUnavailable"].is_null(),
        "host-private availability flag must remain stripped from public wire JSON"
    );
    assert_eq!(
        first_wire["delegation"]["result"]["originalOutputUnavailable"].as_bool(),
        Some(true),
        "compact delegation record JSON must also expose originalOutputUnavailable: true after child deletion"
    );

    // Finish the second child (available-original control) to fire the all-mode fan-in.
    finish_delegation_child_with_assistant_text(
        &state,
        &second.delegation.child_session_id,
        second_output,
    );
    state
        .refresh_delegation_for_child_session(&second.delegation.child_session_id)
        .unwrap();
    let second_page = state
        .get_delegation_result_output(&parent_id, &second.delegation.id, 0, 4096)
        .unwrap();
    assert!(!second_page.summary_fallback);
    assert_eq!(second_page.output, second_output);
    let second_compact = serde_json::to_value(
        state
            .get_delegation_result(&parent_id, &second.delegation.id)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        second_compact["result"]["findingsIncomplete"].as_bool(),
        Some(true)
    );
    assert!(
        second_compact["result"]["originalOutputUnavailable"].is_null(),
        "available sibling control must omit originalOutputUnavailable"
    );
    let second_wire = serde_json::to_value(
        state
            .get_delegation(&parent_id, &second.delegation.id)
            .unwrap(),
    )
    .unwrap();
    assert!(second_wire["delegation"]["result"]["originalOutputUnavailable"].is_null());

    let wake = {
        confirm_parent_wake(&writer, &wake_rx, &parent_id);
        let inner = state.inner.lock().unwrap();
        let parent = inner
            .sessions
            .iter()
            .find(|record| record.session.id == parent_id)
            .unwrap();
        parent
            .session
            .messages
            .iter()
            .find_map(|message| match message {
                Message::Text {
                    author: Author::You,
                    text,
                    ..
                } if text.contains("All-mode fan-in after completed child removal") => {
                    Some(text.clone())
                }
                _ => None,
            })
            .expect("second completion should fire the all-mode fan-in wake")
    };
    let (first_section, second_section) = wake
        .split_once("\n\n---\n\n")
        .expect("all-mode wake should contain both delegation result sections");
    assert!(first_section.contains("### Removed completed explorer"));
    assert!(second_section.contains("### Live sibling explorer"));

    // Removed completed explorer: both Evidence and Findings guidance sections must
    // report unavailable original + incompleteness and never emit a dead paging locator.
    let (first_header, first_body) = first_section
        .split_once("\n\nSummary:\n")
        .expect("section should have header and summary");
    assert!(
        first_header.contains("Original child output is unavailable")
            && first_header.contains("summary fallback")
            && first_header.contains("incomplete"),
        "Evidence guidance must explicitly report unavailable original and incompleteness: {first_header}"
    );
    assert!(!first_header.contains("For full output"));
    assert!(!first_header.contains("\"outputOffset\":0"));
    assert!(!first_header.contains("nextOffsetBytes"));
    assert!(
        first_body.contains("Findings incomplete.")
            && first_body.contains("summary fallback")
            && first_body.contains(&first.delegation.child_session_id),
        "Findings guidance must explicitly report incompleteness and unavailable original: {first_body}"
    );
    assert!(first_body.contains("Visible low finding before truncation."));
    assert!(!first_body.contains("Read the original with `termal_get_session_result`"));
    assert!(!first_body.contains("\"outputOffset\":0"));
    assert!(!first_body.contains("Findings:\n- None"));

    // Live sibling control: exact original is available, so both guidance sections keep
    // the real paging locator and never claim summary fallback.
    let (second_header, second_body) = second_section
        .split_once("\n\nSummary:\n")
        .expect("sibling section should have header and summary");
    assert!(
        second_header
            .contains("For full output add `\"outputOffset\":0` and `\"outputLimit\":4096`")
    );
    assert!(second_header.contains("nextOffsetBytes"));
    assert!(!second_header.contains("summary fallback"));
    assert!(
        second_body
            .contains("Findings incomplete. Read the original with `termal_get_session_result`")
    );
    assert!(second_body.contains("\"outputOffset\":0"));
    assert!(!second_body.contains("summary fallback"));

    // Legacy restored record whose child session is absent and whose persisted
    // `original_output_unavailable` flag defaulted to false must also avoid a dead locator
    // during all-mode fan-in without any transcript I/O.
    let (mut legacy_state, legacy_rx) =
        test_app_state_with_delegation_codex_runtime("legacy-parent");
    let legacy_parent = test_session_id(&legacy_state, Agent::Codex);
    let legacy_sibling = legacy_state
        .create_read_only_delegation(
            &legacy_parent,
            CreateDelegationRequest {
                prompt: "Inspect sibling.".to_owned(),
                title: Some("Legacy wait live sibling".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .unwrap();
    let legacy_record: DelegationRecord = serde_json::from_value(serde_json::json!({
        "id": "delegation-explorer-legacy-absent",
        "parentSessionId": legacy_parent,
        "childSessionId": "session-absent-legacy-child",
        "agent": "Codex",
        "mode": "explorer",
        "writePolicy": { "kind": "readOnly" },
        "title": "Restored absent explorer",
        "prompt": "Explore legacy module.",
        "cwd": "/repo",
        "status": "completed",
        "createdAt": "2026-12-06T00:00:00Z",
        "updatedAt": "2026-12-06T00:01:00Z",
        "result": {
            "delegationId": "delegation-explorer-legacy-absent",
            "childSessionId": "session-absent-legacy-child",
            "status": "completed",
            "summary": "Clipped legacy summary.",
            "findings": [{ "severity": "Low", "message": "Legacy low finding." }],
            "findingsIncomplete": false,
            "changedFiles": [],
            "filesInspected": [],
            "commandsRun": [],
            "notes": []
        }
    }))
    .unwrap();
    assert!(!legacy_record.attempt.original_output_unavailable);
    {
        let mut inner = legacy_state.inner.lock().unwrap();
        inner.delegations.push(legacy_record);
    }
    legacy_state
        .create_delegation_wait(
            &legacy_parent,
            CreateDelegationWaitRequest {
                delegation_ids: vec![
                    "delegation-explorer-legacy-absent".to_owned(),
                    legacy_sibling.delegation.id.clone(),
                ],
                mode: DelegationWaitMode::All,
                title: Some("Legacy absent-child fan-in".to_owned()),
            },
        )
        .unwrap();
    let legacy_writer = super::prompt_delivery::DeliveryWriter::attach(&mut legacy_state);
    let legacy_page = legacy_state
        .get_delegation_result_output(&legacy_parent, "delegation-explorer-legacy-absent", 0, 4096)
        .unwrap();
    assert!(legacy_page.summary_fallback);
    let legacy_compact = serde_json::to_value(
        legacy_state
            .get_delegation_result(&legacy_parent, "delegation-explorer-legacy-absent")
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        legacy_compact["result"]["findingsIncomplete"].as_bool(),
        Some(true)
    );
    assert_eq!(
        legacy_compact["result"]["originalOutputUnavailable"].as_bool(),
        Some(true),
        "legacy absent-child compact result JSON must report originalOutputUnavailable: true"
    );
    let legacy_wire = serde_json::to_value(
        legacy_state
            .get_delegation(&legacy_parent, "delegation-explorer-legacy-absent")
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        legacy_wire["delegation"]["result"]["originalOutputUnavailable"].as_bool(),
        Some(true),
        "legacy absent-child delegation record JSON must report originalOutputUnavailable: true"
    );
    {
        let inner = legacy_state.inner.lock().unwrap();
        let stored = inner
            .delegations
            .iter()
            .find(|record| record.id == "delegation-explorer-legacy-absent")
            .unwrap();
        assert_eq!(
            stored.result.as_ref().unwrap().original_output_unavailable,
            None,
            "state-aware read projection must not mutate stored DelegationResult"
        );
    }
    finish_delegation_child_with_assistant_text(
        &legacy_state,
        &legacy_sibling.delegation.child_session_id,
        second_output,
    );
    legacy_state
        .refresh_delegation_for_child_session(&legacy_sibling.delegation.child_session_id)
        .unwrap();
    confirm_parent_wake(&legacy_writer, &legacy_rx, &legacy_parent);
    let legacy_wake = {
        let inner = legacy_state.inner.lock().unwrap();
        let parent = inner
            .sessions
            .iter()
            .find(|record| record.session.id == legacy_parent)
            .unwrap();
        parent
            .session
            .messages
            .iter()
            .find_map(|message| match message {
                Message::Text {
                    author: Author::You,
                    text,
                    ..
                } if text.contains("Legacy absent-child fan-in") => Some(text.clone()),
                _ => None,
            })
            .expect("sibling completion should fire the legacy absent-child fan-in")
    };
    let (legacy_section, _) = legacy_wake
        .split_once("\n\n---\n\n")
        .expect("legacy wake should contain both sections");
    assert!(legacy_section.contains("### Restored absent explorer"));
    let (legacy_header, legacy_body) = legacy_section
        .split_once("\n\nSummary:\n")
        .expect("legacy section should have header and summary");
    assert!(
        legacy_header.contains("Original child output is unavailable")
            && legacy_header.contains("summary fallback")
            && legacy_header.contains("incomplete"),
        "legacy absent-child Evidence line must report unavailable original and incompleteness: {legacy_header}"
    );
    assert!(!legacy_header.contains("For full output"));
    assert!(!legacy_header.contains("\"outputOffset\":0"));
    assert!(
        legacy_body.contains("Findings incomplete.")
            && legacy_body.contains("summary fallback")
            && legacy_body.contains("session-absent-legacy-child"),
        "legacy absent-child Findings line must report incompleteness and unavailable original: {legacy_body}"
    );
    assert!(!legacy_body.contains("Read the original with `termal_get_session_result`"));
    assert!(!legacy_body.contains("\"outputOffset\":0"));

    // Reviewer control: removing a completed structured Reviewer's child session while a
    // second child keeps an all-mode wait pending must leave the Reviewer contract intact.
    let (review_state, _sender, review_parent) = mailbox_test_state();
    let (review_id, review_child) =
        install_required_review_delegation(&review_state, &review_parent);
    let review_sibling = review_state
        .create_read_only_delegation(
            &review_parent,
            CreateDelegationRequest {
                prompt: "Inspect sibling during review.".to_owned(),
                title: Some("Reviewer wait sibling".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .unwrap();
    review_state
        .create_delegation_wait(
            &review_parent,
            CreateDelegationWaitRequest {
                delegation_ids: vec![review_id.clone(), review_sibling.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Reviewer child removed control fan-in".to_owned()),
            },
        )
        .unwrap();
    let mut clean_review = structured_review_request();
    clean_review.summary = "Clean structured review.".to_owned();
    clean_review.findings.clear();
    review_state
        .submit_delegation_review_result(&review_child, clean_review)
        .unwrap();
    finish_delegation_child_with_assistant_text(&review_state, &review_child, "Review complete.");
    review_state
        .refresh_delegation_for_child_session(&review_child)
        .unwrap();
    review_state.kill_session(&review_child).unwrap();
    {
        let inner = review_state.inner.lock().unwrap();
        let review_record = inner
            .delegations
            .iter()
            .find(|record| record.id == review_id)
            .unwrap();
        assert!(
            !review_record.attempt.original_output_unavailable,
            "removing a completed Reviewer child must not alter Reviewer availability provenance"
        );
    }
    finish_delegation_child_with_assistant_text(
        &review_state,
        &review_sibling.delegation.child_session_id,
        second_output,
    );
    review_state
        .refresh_delegation_for_child_session(&review_sibling.delegation.child_session_id)
        .unwrap();
    let review_wake = {
        let inner = review_state.inner.lock().unwrap();
        let parent = inner
            .sessions
            .iter()
            .find(|record| record.session.id == review_parent)
            .unwrap();
        parent
            .queued_prompts
            .iter()
            .find_map(|queued| {
                queued
                    .pending_prompt
                    .text
                    .contains("Reviewer child removed control fan-in")
                    .then(|| queued.pending_prompt.text.clone())
            })
            .expect("sibling completion should fire the reviewer control fan-in")
    };
    let (review_section, _) = review_wake
        .split_once("\n\n---\n\n")
        .expect("reviewer control wake should contain both sections");
    assert!(review_section.contains("Findings:\n- None"));
    assert!(!review_section.contains("Findings incomplete"));
    assert!(!review_section.contains("summary fallback"));
    let review_compact = serde_json::to_value(
        review_state
            .get_delegation_result(&review_parent, &review_id)
            .unwrap(),
    )
    .unwrap();
    assert!(
        review_compact["result"]["originalOutputUnavailable"].is_null(),
        "Reviewer compact result must always omit originalOutputUnavailable"
    );
    let review_wire = serde_json::to_value(
        review_state
            .get_delegation(&review_parent, &review_id)
            .unwrap(),
    )
    .unwrap();
    assert!(review_wire["delegation"]["result"]["originalOutputUnavailable"].is_null());

    // Cold completed explorer whose retained 64-message SQLite tail contains only
    // non-result command records: fan-in must not perform transcript I/O or promise
    // unconditional original availability, and must emit conditional cold-tail
    // guidance acknowledging `summaryFallback: true` in both guidance sections.
    let (mut cold_state, cold_rx) = test_app_state_with_delegation_codex_runtime("cold-parent");
    let cold_parent = test_session_id(&cold_state, Agent::Codex);
    let cold_first = cold_state
        .create_read_only_delegation(
            &cold_parent,
            CreateDelegationRequest {
                prompt: "Inspect cold module.".to_owned(),
                title: Some("Cold completed explorer".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .unwrap();
    let cold_second = cold_state
        .create_read_only_delegation(
            &cold_parent,
            CreateDelegationRequest {
                prompt: "Inspect warm sibling.".to_owned(),
                title: Some("Cold wait warm sibling".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .unwrap();
    cold_state
        .create_delegation_wait(
            &cold_parent,
            CreateDelegationWaitRequest {
                delegation_ids: vec![
                    cold_first.delegation.id.clone(),
                    cold_second.delegation.id.clone(),
                ],
                mode: DelegationWaitMode::All,
                title: Some("Cold child all-mode fan-in".to_owned()),
            },
        )
        .unwrap();
    let cold_writer = super::prompt_delivery::DeliveryWriter::attach(&mut cold_state);
    {
        let mut inner = cold_state.inner.lock().unwrap();
        let child_index = inner
            .find_session_index(&cold_first.delegation.child_session_id)
            .unwrap();
        let result_id = inner.next_message_id();
        push_message_on_record(
            &mut inner.sessions[child_index],
            Message::Text {
                attachments: Vec::new(),
                id: result_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: long_summary_output.clone(),
                expanded_text: None,
                source: None,
            },
        );
        for step in 0..SESSION_IN_MEMORY_MESSAGE_LIMIT {
            let cmd_id = inner.next_message_id();
            push_message_on_record(
                &mut inner.sessions[child_index],
                Message::Command {
                    id: cmd_id,
                    timestamp: stamp_now(),
                    author: Author::Assistant,
                    command: format!("echo step-{step}"),
                    command_language: Some("shell".to_owned()),
                    output: format!("step-{step}"),
                    output_language: Some("text".to_owned()),
                    status: CommandStatus::Success,
                },
            );
        }
        inner.sessions[child_index].session.status = SessionStatus::Idle;
    }
    cold_state
        .refresh_delegation_for_child_session(&cold_first.delegation.child_session_id)
        .unwrap();
    {
        let mut inner = cold_state.inner.lock().unwrap();
        inner.finish_body_sequence_commits();
        persist_state(cold_state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        let ids = inner
            .sessions
            .iter()
            .map(|record| record.session.id.clone())
            .collect::<Vec<_>>();
        inner.trim_persisted_session_tails(watermark, &ids);
        let cold_child = inner
            .sessions
            .iter()
            .find(|record| record.session.id == cold_first.delegation.child_session_id)
            .unwrap();
        assert!(
            cold_child.session.messages.len() < SESSION_IN_MEMORY_MESSAGE_LIMIT,
            "finished explorer child should be trimmed cold before sibling completion"
        );
    }
    finish_delegation_child_with_assistant_text(
        &cold_state,
        &cold_second.delegation.child_session_id,
        second_output,
    );
    cold_state
        .refresh_delegation_for_child_session(&cold_second.delegation.child_session_id)
        .unwrap();
    confirm_parent_wake(&cold_writer, &cold_rx, &cold_parent);
    let cold_wake = {
        let inner = cold_state.inner.lock().unwrap();
        // Rendering the fan-in must not hydrate the cold child in memory.
        let cold_child = inner
            .sessions
            .iter()
            .find(|record| record.session.id == cold_first.delegation.child_session_id)
            .unwrap();
        assert!(cold_child.session.messages.len() < SESSION_IN_MEMORY_MESSAGE_LIMIT);
        let parent = inner
            .sessions
            .iter()
            .find(|record| record.session.id == cold_parent)
            .unwrap();
        parent
            .session
            .messages
            .iter()
            .find_map(|message| match message {
                Message::Text {
                    author: Author::You,
                    text,
                    ..
                } if text.contains("Cold child all-mode fan-in") => Some(text.clone()),
                _ => None,
            })
            .expect("sibling completion should fire the cold-child fan-in")
    };
    let cold_compact = serde_json::to_value(
        cold_state
            .get_delegation_result(&cold_parent, &cold_first.delegation.id)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        cold_compact["result"]["findingsIncomplete"].as_bool(),
        Some(true)
    );
    assert!(
        cold_compact["result"]["originalOutputUnavailable"].is_null(),
        "ColdUnchecked compact result must omit originalOutputUnavailable without transcript I/O"
    );
    let cold_wire = serde_json::to_value(
        cold_state
            .get_delegation(&cold_parent, &cold_first.delegation.id)
            .unwrap(),
    )
    .unwrap();
    assert!(cold_wire["delegation"]["result"]["originalOutputUnavailable"].is_null());
    {
        let inner = cold_state.inner.lock().unwrap();
        let cold_child = inner
            .sessions
            .iter()
            .find(|record| record.session.id == cold_first.delegation.child_session_id)
            .unwrap();
        assert!(
            cold_child.session.messages.len() < SESSION_IN_MEMORY_MESSAGE_LIMIT,
            "compact result reads must not hydrate cold child transcript"
        );
    }
    let cold_page = cold_state
        .get_delegation_result_output(&cold_parent, &cold_first.delegation.id, 0, 4096)
        .unwrap();
    assert!(
        cold_page.summary_fallback,
        "hydrating only the 64-command cold tail has no assistant candidate and returns summaryFallback=true"
    );
    let (cold_section, _) = cold_wake
        .split_once("\n\n---\n\n")
        .expect("cold-child wake should contain both sections");
    assert!(cold_section.contains("### Cold completed explorer"));
    let (cold_header, cold_body) = cold_section
        .split_once("\n\nSummary:\n")
        .expect("cold section should have header and summary");
    assert!(
        cold_header.contains("cold on disk")
            && cold_header.contains("summaryFallback: true")
            && cold_header.contains("incomplete")
            && cold_header.contains("\"outputOffset\":0"),
        "cold Evidence guidance must be conditional and acknowledge summaryFallback: {cold_header}"
    );
    assert!(!cold_header.contains("For full output add"));
    assert!(
        cold_body.contains("Findings incomplete.")
            && cold_body.contains("cold transcript")
            && cold_body.contains("summaryFallback: true")
            && cold_body.contains("\"outputOffset\":0"),
        "cold Findings guidance must be conditional and acknowledge summaryFallback: {cold_body}"
    );
    assert!(!cold_body.contains("Read the original with `termal_get_session_result`"));
    let _ = fs::remove_file(cold_state.persistence_path.as_path());

    // Untrusted/stale originalOutputUnavailable values in persisted JSON must be
    // ignored on deserialization (`skip_deserializing`) so outbound projection
    // always reflects host state.
    let deserialized_stale: DelegationResult = serde_json::from_value(serde_json::json!({
        "delegationId": "delegation-stale",
        "childSessionId": "child-stale",
        "status": "completed",
        "summary": "Clean.",
        "originalOutputUnavailable": true
    }))
    .unwrap();
    assert_eq!(deserialized_stale.original_output_unavailable, None);
}

fn assert_explorer_result_delivery(
    output: &str,
    expected_severities: &[&str],
    expected_findings_incomplete: bool,
) {
    let (response, wake) = explorer_result_and_resume_wake(output);
    assert_eq!(
        response
            .result
            .findings
            .iter()
            .map(|finding| finding.severity.as_str())
            .collect::<Vec<_>>(),
        expected_severities,
        "the compact result must preserve all severities; fan-in wake: {wake}"
    );
    assert_eq!(
        response.result.findings_incomplete,
        Some(expected_findings_incomplete),
        "unexpected findingsIncomplete for compact result; fan-in wake: {wake}"
    );
    assert!(response.result.files_inspected.is_empty());
    if expected_severities.is_empty() && !expected_findings_incomplete {
        assert!(wake.contains("Findings:\n- None"));
    } else {
        assert!(!wake.contains("Findings:\n- None"));
        if expected_findings_incomplete {
            assert!(wake.contains("Findings incomplete"));
        } else {
            assert!(!wake.contains("Findings incomplete"));
        }
        for finding in &response.result.findings {
            assert!(
                wake.contains(&format_delegation_finding(finding)),
                "wake must retain {}",
                finding.message
            );
        }
    }
    assert!(wake.contains("inspected files: 0"));
}

fn explorer_result_and_resume_wake(output: &str) -> (DelegationResultResponse, String) {
    let (mut state, wake_rx) = test_app_state_with_delegation_codex_runtime("wait-parent");
    let parent_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_id,
            CreateDelegationRequest {
                prompt: "Explore the implementation and report findings.".to_owned(),
                title: Some("Explorer result delivery".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .unwrap();
    state
        .create_delegation_wait(
            &parent_id,
            CreateDelegationWaitRequest {
                delegation_ids: vec![created.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Explorer result wake".to_owned()),
            },
        )
        .unwrap();
    let writer = super::prompt_delivery::DeliveryWriter::attach(&mut state);
    finish_delegation_child_with_assistant_text(
        &state,
        &created.delegation.child_session_id,
        output,
    );
    state
        .refresh_delegation_for_child_session(&created.delegation.child_session_id)
        .unwrap();
    let response = state
        .get_delegation_result(&parent_id, &created.delegation.id)
        .unwrap();
    let raw = state
        .get_delegation_result_output(&parent_id, &created.delegation.id, 0, 8192)
        .unwrap();
    assert_eq!(raw.output, output);
    assert!(raw.complete);
    assert!(!raw.summary_fallback);
    confirm_parent_wake(&writer, &wake_rx, &parent_id);
    let inner = state.inner.lock().unwrap();
    let parent = inner
        .sessions
        .iter()
        .find(|record| record.session.id == parent_id)
        .unwrap();
    let wake = parent
        .session
        .messages
        .iter()
        .find_map(|message| match message {
            Message::Text {
                author: Author::You,
                text,
                ..
            } if text.contains("Explorer result wake") => Some(text),
            _ => None,
        })
        .expect("the terminal explorer should wake its waiting parent");
    (response, wake.clone())
}

#[test]
fn delegation_wait_fan_in_keeps_findings_and_freeze_notes_without_evidence_lists() {
    let mut record: DelegationRecord = serde_json::from_value(json!({
        "id": "delegation-compact", "parentSessionId": "parent", "childSessionId": "child",
        "mode": "reviewer", "status": "completed", "title": "Review", "prompt": "Review this",
        "cwd": "/repo", "agent": "Codex", "writePolicy": {"kind": "readOnly"}, "createdAt": "now"
    }))
    .unwrap();
    let envelope: DelegationReviewMailboxResult = serde_json::from_value(json!({
        "schemaVersion": 1, "kind": "review-result",
        "delegationId": record.id, "childSessionId": record.child_session_id,
        "submissionAttempt": 1, "status": "completed", "summary": "Review finished",
        "findings": [{"severity": "Medium", "file": "src/bug.rs", "line": 12,
            "message": "The actual finding"}],
        "commandsRun": [{"command": "long command body".repeat(1_000), "status": "error"}],
        "filesInspected": ["src/large-list-entry.rs"],
        "notes": ["Freeze verification: verified=true; fingerprint abc",
            "Inspected only Rust sources; frontend behavior was not verified",
            "Inspected the freeze manifest; verification unavailable because the fingerprint was missing"],
        "suggestedTrackerUpdates": ["investigate finding"]
    })).unwrap();
    record.result = Some(Box::new(delegation_result_from_review_envelope(&envelope)));
    let result_json = serde_json::to_value(record.result.as_ref().unwrap()).unwrap();
    assert_eq!(
        result_json["filesInspected"],
        json!(["src/large-list-entry.rs"])
    );
    assert_eq!(result_json["notes"][1], envelope.notes[1]);
    assert_eq!(result_json["notes"][2], envelope.notes[2]);
    let original = record.result.clone();
    let prompt = delegation_wait_result_section(&record);
    assert!(prompt.contains("Status: completed"));
    assert!(prompt.contains("Medium `src/bug.rs:12` - The actual finding"));
    assert!(prompt.contains("Freeze verification: verified=true; fingerprint abc"));
    assert!(prompt.contains("Suggested tracker update: investigate finding"));
    assert!(prompt.contains("commands: 1; errors: 1; unfinished/unknown: 0; inspected files: 1"));
    assert!(prompt.contains(&envelope.notes[1]));
    assert!(prompt.contains(&envelope.notes[2]));
    assert!(prompt.contains("termal_get_session_result"));
    assert!(!prompt.contains("long command body"));
    assert!(!prompt.contains("src/large-list-entry.rs"));
    assert_eq!(
        record.result, original,
        "the result endpoint must retain all evidence"
    );
    let mut legacy = result_json;
    legacy.as_object_mut().unwrap().remove("filesInspected");
    legacy["notes"] = json!(["Inspected src/legacy.rs"]);
    record.result = Some(serde_json::from_value(legacy).unwrap());
    let legacy_prompt = delegation_wait_result_section(&record);
    assert!(legacy_prompt.contains("Inspected src/legacy.rs"));
    assert!(legacy_prompt.contains("inspected files: 0"));
    record.status = DelegationStatus::Failed;
    record.result = None;
    let missing = delegation_wait_result_section(&record);
    assert!(missing.contains("Status: failed"));
    assert!(missing.contains("No result summary was recorded."));
    assert!(missing.contains("Evidence: unavailable (no result was recorded)"));
    assert!(!missing.contains("errors: 0"));
}

#[test]
fn delegation_wait_fan_in_reports_unfinished_and_unknown_command_statuses() {
    let record: DelegationRecord = serde_json::from_value(json!({
        "id": "delegation-statuses", "parentSessionId": "parent", "childSessionId": "child",
        "mode": "explorer", "status": "completed", "title": "Explore", "prompt": "Inspect",
        "cwd": "/repo", "agent": "Codex", "writePolicy": {"kind": "readOnly"}, "createdAt": "now",
        "result": {"delegationId": "delegation-statuses", "childSessionId": "child",
            "status": "completed", "summary": "Exploration ended.",
            "commandsRun": [
                {"command": "successful command", "status": "success"},
                {"command": "failed command", "status": "error"},
                {"command": "unfinished command", "status": "running"},
                {"command": "unclassified command", "status": "unknown"}
            ]}
    }))
    .unwrap();
    let prompt = delegation_wait_result_section(&record);
    assert!(
        prompt
            .contains("recorded commands: 4; errors: 1; unfinished/unknown: 2; inspected files: 0")
    );
    assert!(prompt.contains("termal_get_session_result"));
    assert!(!prompt.contains("successful command"));
    assert!(!prompt.contains("failed command"));
    assert!(prompt.contains("Findings incomplete"));
    assert!(
        record
            .result
            .as_ref()
            .unwrap()
            .findings_incomplete
            .is_none()
    );
    assert!(!prompt.contains("unfinished command"));
    assert!(!prompt.contains("unclassified command"));
}

#[test]
fn delegation_wait_large_workspace_observations_do_not_hide_sibling_findings() {
    let mut first: DelegationRecord = serde_json::from_value(json!({
        "id": "first", "parentSessionId": "parent", "childSessionId": "child",
        "mode": "reviewer", "status": "completed", "title": "First", "prompt": "Review",
        "cwd": "/repo", "agent": "Codex", "writePolicy": {"kind": "readOnly"}, "createdAt": "now",
        "result": {"delegationId": "first", "childSessionId": "child", "status": "completed", "summary": "First summary"}
    })).unwrap();
    let mut second = first.clone();
    second.id = "second".to_owned();
    second.title = "Second".to_owned();
    second
        .result
        .as_mut()
        .unwrap()
        .findings
        .push(DelegationFinding {
            severity: "Medium".to_owned(),
            file: None,
            line: None,
            message: "Sibling finding must survive".to_owned(),
        });
    // Legacy packets may contain arbitrarily many paths. The API bounds its
    // projection, and fan-in must not render even that entire retained list.
    first.result.as_mut().unwrap().changed_files = (0..5000)
        .map(|n| format!("src/observation-{n:04}-{}", "x".repeat(100)))
        .collect();
    let original = first.result.clone();
    let wait = DelegationWaitRecord {
        id: "wait".to_owned(),
        parent_session_id: "parent".to_owned(),
        delegation_ids: vec![first.id.clone(), second.id.clone()],
        mode: DelegationWaitMode::All,
        created_at: stamp_now(),
        title: None,
    };
    let prompt = limit_delegation_wait_resume_prompt(build_delegation_wait_resume_prompt(
        &wait,
        &[&first, &second],
        &[&first, &second],
        &[],
    ));
    assert!(prompt.contains("Sibling finding must survive"));
    assert!(prompt.contains("additional paths omitted"));
    assert!(!prompt.contains("src/observation-"));
    assert!(!prompt.contains(DELEGATION_WAIT_RESUME_TRUNCATED_MARKER));
    assert_eq!(
        first.result, original,
        "read projection must not mutate history"
    );
    let normalized =
        delegation_result_for_policy(first.result.as_ref().unwrap(), &first.write_policy);
    assert!(normalized.changed_files.is_empty());
    assert_eq!(
        normalized.observed_workspace_changes.len() + normalized.observed_workspace_changes_omitted,
        5000
    );
}

fn assert_delegation_wait_response_serializes_queue_flags(
    response: &DelegationWaitResponse,
    resume_prompt_queued: bool,
    resume_dispatch_requested: bool,
) {
    let value = serde_json::to_value(response).expect("wait response should serialize");
    assert_eq!(value["resumePromptQueued"], resume_prompt_queued);
    assert_eq!(value["resumeDispatchRequested"], resume_dispatch_requested);
    assert!(value.get("resume_prompt_queued").is_none());
    assert!(value.get("resume_dispatch_requested").is_none());
}

#[test]
fn delegation_wait_resume_respects_a_preexisting_user_queue_barrier() {
    let state = test_app_state();
    let parent_session_id = test_session_id(&state, Agent::Codex);
    let mut inner = state.inner.lock().expect("state mutex poisoned");
    let parent_index = inner
        .find_session_index(&parent_session_id)
        .expect("parent should exist");
    queue_prompt_on_record(
        inner
            .session_mut_by_index(parent_index)
            .expect("parent should exist"),
        PendingPrompt {
            engram_interrupted: false,
            is_engram_retained: false,
            attachments: Vec::new(),
            id: "preexisting-user-barrier".to_owned(),
            timestamp: stamp_now(),
            text: "user prompt committed before restart".to_owned(),
            expanded_text: None,
            source: None,
        },
        Vec::new(),
    );

    let result = queue_native_wait_resume_locked(
        &mut inner,
        &parent_session_id,
        "workflow resume queued during boot".to_owned(),
        crate::prompt_queue::wait_delivery::Source::Delegation(
            &super::session_stop_idle_wait::seeded_delegation_wait("barrier", &parent_session_id),
        ),
        &mut Vec::new(),
    );

    assert!(result.prompt_queued);
    assert!(
        !result.dispatch_requested,
        "a workflow resume must not turn restart into activation for an older user prompt"
    );
    let parent = inner
        .sessions
        .iter()
        .find(|record| record.session.id == parent_session_id)
        .expect("parent should exist");
    assert_eq!(parent.queued_prompts.len(), 2);
    assert_eq!(parent.queued_prompts[0].source, QueuedPromptSource::User);
    assert_eq!(
        parent.queued_prompts[1].source,
        QueuedPromptSource::Orchestrator
    );
}

#[test]
fn delegation_wait_all_queues_consolidated_parent_resume_after_children_finish() {
    let (mut state, wake_rx) = test_app_state_with_delegation_codex_runtime("wait-parent");
    let parent_session_id = test_session_id(&state, Agent::Codex);
    let first = state
        .create_read_only_delegation(
            &parent_session_id,
            CreateDelegationRequest {
                prompt: "Review backend wait flow.".to_owned(),
                title: Some("Backend Review".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("first delegation should be created");
    let second = state
        .create_read_only_delegation(
            &parent_session_id,
            CreateDelegationRequest {
                prompt: "Review frontend wait flow.".to_owned(),
                title: Some("Frontend Review".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("second delegation should be created");
    mark_delegation_as_unstructured_explorer(&state, &first.delegation.id);
    mark_delegation_as_unstructured_explorer(&state, &second.delegation.id);

    let wait = state
        .create_delegation_wait(
            &parent_session_id,
            CreateDelegationWaitRequest {
                delegation_ids: vec![first.delegation.id.clone(), second.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Reviewer fan-in".to_owned()),
            },
        )
        .expect("wait should be scheduled");
    let writer = super::prompt_delivery::DeliveryWriter::attach(&mut state);
    assert!(!wait.resume_prompt_queued);
    assert!(!wait.resume_dispatch_requested);
    assert_delegation_wait_response_serializes_queue_flags(&wait, false, false);
    let snapshot = state.snapshot();
    assert_eq!(snapshot.delegation_waits.len(), 1);
    assert_eq!(snapshot.delegation_waits[0].id, wait.wait.id);
    assert_eq!(
        snapshot.delegation_waits[0].delegation_ids,
        vec![first.delegation.id.clone(), second.delegation.id.clone()]
    );

    finish_delegation_child_with_assistant_text(
        &state,
        &first.delegation.child_session_id,
        "## Result\n\nStatus: completed\n\n### Summary\nBackend side is clean.\n\n### Findings: Code Review — 2026-08-02\n\n#### Changes Reviewed\n- Backend wait flow.\n\n#### Actionable\n\n| Severity | Location | Finding |\n|---|---|---|\n| High | [src/delegations.rs:1413](/repo/src/delegations.rs:1413) | Resume prompt drops child findings. |\n\n#### Informational\n- No other issues.\n\n### Notes\n- Backend wait path inspected.",
    );
    state
        .refresh_delegation_for_child_session(&first.delegation.child_session_id)
        .expect("first refresh should complete");
    {
        let inner = state.inner.lock().expect("state mutex poisoned");
        assert_eq!(inner.delegation_waits.len(), 1);
        let parent = inner
            .sessions
            .iter()
            .find(|record| record.session.id == parent_session_id)
            .expect("parent should exist");
        assert!(
            parent.queued_prompts.is_empty(),
            "all-mode wait should not resume before every child is terminal"
        );
    }

    finish_delegation_child_with_assistant_text(
        &state,
        &second.delegation.child_session_id,
        "## Result\n\nStatus: completed\n\nSummary:\nFrontend side is clean.",
    );
    state
        .refresh_delegation_for_child_session(&second.delegation.child_session_id)
        .expect("second refresh should complete and resume parent");

    confirm_parent_wake(&writer, &wake_rx, &parent_session_id);
    let inner = state.inner.lock().expect("state mutex poisoned");
    assert!(inner.delegation_waits.is_empty());
    let parent = inner
        .sessions
        .iter()
        .find(|record| record.session.id == parent_session_id)
        .expect("parent should exist");
    let resume_text = parent
        .session
        .messages
        .iter()
        .find_map(|message| match message {
            Message::Text {
                author: Author::You,
                text,
                ..
            } if text.contains("Reviewer fan-in") => Some(text),
            _ => None,
        })
        .expect("parent should receive consolidated resume prompt");
    assert!(resume_text.contains(&first.delegation.id));
    assert!(resume_text.contains("Backend side is clean."));
    assert!(
        resume_text
            .contains("High `src/delegations.rs:1413` - Resume prompt drops child findings.")
    );
    assert!(resume_text.contains("Backend wait path inspected."));
    assert!(resume_text.contains(&second.delegation.id));
    assert!(resume_text.contains("Frontend side is clean."));
}

#[test]
fn create_delegation_wait_reports_queue_result_for_returned_wait_only() {
    let state = test_app_state();
    let parent_session_id = test_session_id(&state, Agent::Codex);
    let first = state
        .create_read_only_delegation(
            &parent_session_id,
            CreateDelegationRequest {
                prompt: "Review first finished work.".to_owned(),
                title: Some("First Finished Review".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("first delegation should be created");
    let second = state
        .create_read_only_delegation(
            &parent_session_id,
            CreateDelegationRequest {
                prompt: "Review second finished work.".to_owned(),
                title: Some("Second Finished Review".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("second delegation should be created");

    finish_delegation_child_with_assistant_text(
        &state,
        &first.delegation.child_session_id,
        "## Result\n\nStatus: completed\n\nSummary:\nFirst review finished before the wait was scheduled.",
    );
    state
        .refresh_delegation_for_child_session(&first.delegation.child_session_id)
        .expect("first delegation should be marked terminal");
    finish_delegation_child_with_assistant_text(
        &state,
        &second.delegation.child_session_id,
        "## Result\n\nStatus: completed\n\nSummary:\nSecond review finished before the wait was scheduled.",
    );
    state
        .refresh_delegation_for_child_session(&second.delegation.child_session_id)
        .expect("second delegation should be marked terminal");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        inner.delegation_waits.push(DelegationWaitRecord {
            id: "delegation-wait-preexisting".to_owned(),
            parent_session_id: parent_session_id.clone(),
            delegation_ids: vec![first.delegation.id.clone()],
            mode: DelegationWaitMode::All,
            created_at: stamp_now(),
            title: Some("Preexisting terminal fan-in".to_owned()),
        });
    }

    let wait = state
        .create_delegation_wait(
            &parent_session_id,
            CreateDelegationWaitRequest {
                delegation_ids: vec![second.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Returned terminal fan-in".to_owned()),
            },
        )
        .expect("returned wait should be accepted");

    assert!(wait.resume_prompt_queued);
    assert!(
        !wait.resume_dispatch_requested,
        "dispatch requested by a different same-parent wait must not leak into this response"
    );
}

#[test]
fn removing_delegation_parent_consumes_pending_wait_with_parent_removed_reason() {
    let state = test_app_state();
    state.select_test_scripted_engram_budget_clock();
    let parent_session_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_session_id,
            CreateDelegationRequest {
                prompt: "Review parent-removal wait cleanup.".to_owned(),
                title: Some("Parent Removal Wait".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("delegation should be created");
    let mut delta_events = state.subscribe_delta_events();
    let wait = state
        .create_delegation_wait(
            &parent_session_id,
            CreateDelegationWaitRequest {
                delegation_ids: vec![created.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Parent removal fan-in".to_owned()),
            },
        )
        .expect("wait should be scheduled");
    assert!(
        !wait.resume_prompt_queued,
        "running child should leave the wait pending"
    );
    let second_wait = state
        .create_delegation_wait(
            &parent_session_id,
            CreateDelegationWaitRequest {
                delegation_ids: vec![created.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Second parent removal fan-in".to_owned()),
            },
        )
        .expect("second wait should be scheduled");
    assert!(
        !second_wait.resume_prompt_queued,
        "running child should leave the second wait pending"
    );
    let wait_ids = BTreeSet::from([wait.wait.id.clone(), second_wait.wait.id.clone()]);

    state
        .kill_session(&parent_session_id)
        .expect("parent removal should succeed");

    let inner = state.inner.lock().expect("state mutex poisoned");
    assert!(
        inner
            .delegation_waits
            .iter()
            .all(|record| !wait_ids.contains(&record.id)),
        "parent-owned waits should be removed instead of orphaned"
    );
    assert!(
        inner
            .sessions
            .iter()
            .all(|record| record.session.id != created.delegation.child_session_id),
        "parent removal should cascade-delete the running child session"
    );
    let delegation = inner
        .delegations
        .iter()
        .find(|delegation| delegation.id == created.delegation.id)
        .expect("delegation record should remain");
    assert_eq!(delegation.status, DelegationStatus::Failed);
    drop(inner);

    let mut consumed_wait_ids = BTreeSet::new();
    let mut created_wait_ids = BTreeSet::new();
    loop {
        let payload = match delta_events.try_recv() {
            Ok(payload) => payload,
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(count)) => {
                panic!("wait identity test lost {count} published deltas");
            }
            Err(_) => break,
        };
        let event: DeltaEvent =
            serde_json::from_str(&payload).expect("delta event should deserialize");
        match event {
            DeltaEvent::DelegationWaitCreated {
                server_instance_id,
                wait,
                ..
            } => {
                assert_eq!(server_instance_id, state.server_instance_id);
                created_wait_ids.insert(wait.id);
            }
            DeltaEvent::DelegationWaitConsumed {
                server_instance_id,
                wait_id,
                parent_session_id: consumed_parent_session_id,
                reason,
                ..
            } if wait_ids.contains(&wait_id) => {
                assert_eq!(server_instance_id, state.server_instance_id);
                assert_eq!(consumed_parent_session_id, parent_session_id);
                assert_eq!(reason, DelegationWaitConsumedReason::ParentSessionRemoved);
                consumed_wait_ids.insert(wait_id);
            }
            _ => {}
        }
    }
    assert_eq!(created_wait_ids, wait_ids);
    assert_eq!(
        consumed_wait_ids, wait_ids,
        "parent removal should publish reasoned wait-consumed deltas"
    );
}

#[test]
fn removing_delegation_parent_consumes_already_satisfied_wait_with_parent_removed_reason() {
    let state = test_app_state();
    state.select_test_scripted_engram_budget_clock();
    let parent_session_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_session_id,
            CreateDelegationRequest {
                prompt: "Review satisfied parent-removal wait cleanup.".to_owned(),
                title: Some("Satisfied Parent Removal Wait".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("delegation should be created");
    let wait = state
        .create_delegation_wait(
            &parent_session_id,
            CreateDelegationWaitRequest {
                delegation_ids: vec![created.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Already satisfied parent removal fan-in".to_owned()),
            },
        )
        .expect("wait should be scheduled");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let delegation_index = inner
            .find_delegation_index(&created.delegation.id)
            .expect("delegation should exist");
        let delegation = inner
            .delegations
            .get_mut(delegation_index)
            .expect("delegation index should be valid");
        delegation.status = DelegationStatus::Completed;
        delegation.completed_at = Some(stamp_now());
        delegation.result = Some(Box::new(DelegationResult {
            base_revision: None,
            worktree_path: None,
            worker_output_unavailable: None,
            original_output_unavailable: None,
            reviewer_mcp_observations: Vec::new(),
            delegation_id: created.delegation.id.clone(),
            child_session_id: created.delegation.child_session_id.clone(),
            status: DelegationStatus::Completed,
            summary: "Completed before parent removal.".to_owned(),
            findings: Vec::new(),
            findings_incomplete: None,
            changed_files: Vec::new(),
            observed_workspace_changes: Vec::new(),
            observed_workspace_changes_omitted: 0,
            files_inspected: Vec::new(),
            commands_run: Vec::new(),
            notes: Vec::new(),
        }));
        inner.mark_delegation_mutated(delegation_index);
    }

    let mut delta_events = state.subscribe_delta_events();
    while delta_events.try_recv().is_ok() {}
    state
        .kill_session(&parent_session_id)
        .expect("parent removal should succeed");

    let inner = state.inner.lock().expect("state mutex poisoned");
    assert!(
        inner
            .delegation_waits
            .iter()
            .all(|record| record.id != wait.wait.id),
        "already-satisfied parent-owned wait should be removed"
    );
    assert!(
        inner
            .sessions
            .iter()
            .all(|record| record.session.id != created.delegation.child_session_id),
        "parent removal should cascade-delete terminal child sessions too"
    );
    drop(inner);

    let mut saw_parent_removed_consumption = false;
    while let Ok(payload) = delta_events.try_recv() {
        let event: DeltaEvent =
            serde_json::from_str(&payload).expect("delta event should deserialize");
        if let DeltaEvent::DelegationWaitConsumed {
            wait_id,
            parent_session_id: consumed_parent_session_id,
            reason,
            ..
        } = event
        {
            if wait_id == wait.wait.id {
                assert_eq!(consumed_parent_session_id, parent_session_id);
                assert_eq!(reason, DelegationWaitConsumedReason::ParentSessionRemoved);
                saw_parent_removed_consumption = true;
            }
        }
    }
    assert!(
        saw_parent_removed_consumption,
        "already-satisfied wait should not be mislabeled as normal completion"
    );
}

#[test]
fn boot_reconciliation_drops_unsatisfied_wait_with_missing_parent_and_running_target() {
    let (temp_root, project_root, persistence_path, templates_path) = temp_delegation_state_paths();
    let wait_id = "delegation-wait-removed-parent-unsatisfied".to_owned();
    let delegation_id;
    {
        let state = boot_on_delegation_root(&temp_root, || {
            AppState::new_with_paths(
                project_root.to_string_lossy().into_owned(),
                persistence_path.clone(),
                templates_path.clone(),
            )
            .expect("state should boot")
        });
        install_delegation_codex_runtime(&state, "delegation-wait-missing-parent-target");
        let other_parent_session_id = test_session_id(&state, Agent::Codex);
        let other_delegation = state
            .create_read_only_delegation(
                &other_parent_session_id,
                CreateDelegationRequest {
                    prompt: "Keep running while a stale wait owner is missing.".to_owned(),
                    title: Some("Still Running Review".to_owned()),
                    cwd: None,
                    agent: Some(Agent::Codex),
                    model: None,
                    mode: Some(DelegationMode::Reviewer),
                    write_policy: Some(DelegationWritePolicy::ReadOnly),
                },
            )
            .expect("delegation should be created");
        delegation_id = other_delegation.delegation.id.clone();
        {
            let mut inner = state.inner.lock().expect("state mutex poisoned");
            let delegation_index = inner
                .find_delegation_index(&delegation_id)
                .expect("delegation should exist");
            let child_session_id = inner.delegations[delegation_index].child_session_id.clone();
            inner.delegations[delegation_index].parent_session_id =
                "session-missing-parent".to_owned();
            let child_index = inner
                .find_session_index(&child_session_id)
                .expect("child session should exist");
            let child = inner
                .session_mut_by_index(child_index)
                .expect("child session index should be valid");
            child.remote_id = Some("remote-recovery-skip".to_owned());
            child.remote_session_id = Some("remote-running-child".to_owned());
            child.session.status = SessionStatus::Active;
            inner.delegation_waits.push(DelegationWaitRecord {
                id: wait_id.clone(),
                parent_session_id: "session-missing-parent".to_owned(),
                delegation_ids: vec![delegation_id.clone()],
                mode: DelegationWaitMode::All,
                created_at: stamp_now(),
                title: Some("Unsatisfied removed-parent fan-in".to_owned()),
            });
            state.commit_locked(&mut inner).unwrap();
        }
        state.shutdown_persist_blocking();
    }

    let restarted = boot_on_delegation_root(&temp_root, || {
        AppState::new_with_paths(
            project_root.to_string_lossy().into_owned(),
            persistence_path.clone(),
            templates_path.clone(),
        )
        .expect("state should reload")
    });

    let inner = restarted.inner.lock().expect("state mutex poisoned");
    assert!(
        inner
            .delegation_waits
            .iter()
            .all(|record| record.id != wait_id),
        "boot reconciliation should drop stale waits with missing parents even when targets are still running"
    );
    let delegation = inner
        .delegations
        .iter()
        .find(|delegation| delegation.id == delegation_id)
        .expect("target delegation should remain after stale wait cleanup");
    assert_eq!(delegation.status, DelegationStatus::Running);
    drop(inner);
    restarted.shutdown_persist_blocking();
    // The guarded root removes the project and the store with its last owner.
    drop(restarted);
}

#[test]
fn delegation_wait_consumed_delta_requires_reason() {
    let error = match serde_json::from_value::<DeltaEvent>(json!({
        "type": "delegationWaitConsumed",
        "revision": 42,
        "serverInstanceId": "instance-1",
        "waitId": "delegation-wait-current",
        "parentSessionId": "session-current"
    })) {
        Ok(_) => panic!("current wait-consumed deltas must carry their reason"),
        Err(error) => error,
    };

    assert!(error.to_string().contains("missing field `reason`"));
}

#[test]
fn delegation_wait_consumed_delta_serializes_reason() {
    for (reason, expected_reason) in [
        (DelegationWaitConsumedReason::Completed, "completed"),
        (
            DelegationWaitConsumedReason::ParentSessionStopped,
            "parentSessionStopped",
        ),
        (
            DelegationWaitConsumedReason::ParentSessionRemoved,
            "parentSessionRemoved",
        ),
    ] {
        let event = DeltaEvent::DelegationWaitConsumed {
            revision: 42,
            server_instance_id: "instance-1".to_owned(),
            wait_id: "delegation-wait-serialized".to_owned(),
            parent_session_id: "session-parent".to_owned(),
            reason,
        };

        let value = serde_json::to_value(&event).expect("wait-consumed delta should serialize");

        assert_eq!(value["type"], "delegationWaitConsumed");
        assert_eq!(value["serverInstanceId"], "instance-1");
        assert_eq!(value["revision"], 42);
        assert_eq!(value["waitId"], "delegation-wait-serialized");
        assert_eq!(value["parentSessionId"], "session-parent");
        assert_eq!(value["reason"], expected_reason);

        let decoded: DeltaEvent =
            serde_json::from_value(value).expect("serialized delta should round-trip");
        match decoded {
            DeltaEvent::DelegationWaitConsumed {
                revision,
                server_instance_id,
                wait_id,
                parent_session_id,
                reason: decoded_reason,
            } => {
                assert_eq!(revision, 42);
                assert_eq!(server_instance_id, "instance-1");
                assert_eq!(wait_id, "delegation-wait-serialized");
                assert_eq!(parent_session_id, "session-parent");
                assert_eq!(decoded_reason, reason);
            }
            _ => panic!("expected wait-consumed delta"),
        }
    }
}

#[test]
fn delegation_wait_deltas_keep_server_identity_and_decode_legacy_payloads() {
    for mut value in [
        json!({
            "type": "delegationWaitCreated", "revision": 1, "serverInstanceId": "instance-1",
            "wait": {
                "id": "wait-1", "parentSessionId": "parent", "delegationIds": ["child"],
                "mode": "all", "createdAt": "now"
            }
        }),
        json!({
            "type": "delegationWaitConsumed", "revision": 1, "serverInstanceId": "instance-1",
            "waitId": "wait-1", "parentSessionId": "parent", "reason": "completed"
        }),
    ] {
        let event: DeltaEvent = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(event).unwrap()["serverInstanceId"],
            "instance-1"
        );
        value.as_object_mut().unwrap().remove("serverInstanceId");
        let untagged: DeltaEvent = serde_json::from_value(value).unwrap();
        assert_eq!(
            serde_json::to_value(untagged).unwrap()["serverInstanceId"],
            ""
        );
    }
}

#[test]
fn delegation_wait_resume_dispatch_failed_delta_serializes_parent_and_error() {
    let event = DeltaEvent::DelegationWaitResumeDispatchFailed {
        revision: 42,
        parent_session_id: "session-parent".to_owned(),
        error: "failed to inspect queued resume".to_owned(),
    };

    let value = serde_json::to_value(&event).expect("dispatch failure delta should serialize");

    assert_eq!(value["type"], "delegationWaitResumeDispatchFailed");
    assert_eq!(value["revision"], 42);
    assert_eq!(value["parentSessionId"], "session-parent");
    assert_eq!(value["error"], "failed to inspect queued resume");

    let decoded: DeltaEvent =
        serde_json::from_value(value).expect("serialized delta should round-trip");
    match decoded {
        DeltaEvent::DelegationWaitResumeDispatchFailed {
            revision,
            parent_session_id,
            error,
        } => {
            assert_eq!(revision, 42);
            assert_eq!(parent_session_id, "session-parent");
            assert_eq!(error, "failed to inspect queued resume");
        }
        _ => panic!("expected wait resume dispatch failure delta"),
    }
}

#[test]
fn delegation_wait_normalizes_parent_id_and_rejects_oversized_title() {
    let state = test_app_state();
    let parent_session_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_session_id,
            CreateDelegationRequest {
                prompt: "Review wait validation.".to_owned(),
                title: Some("Wait Validation".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("delegation should be created");

    let oversized_title = "x".repeat(MAX_DELEGATION_TITLE_CHARS + 1);
    let err = match state.create_delegation_wait(
        &parent_session_id,
        CreateDelegationWaitRequest {
            delegation_ids: vec![created.delegation.id.clone()],
            mode: DelegationWaitMode::All,
            title: Some(oversized_title),
        },
    ) {
        Ok(_) => panic!("oversized wait title should be rejected"),
        Err(err) => err,
    };
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        err.message,
        format!("delegation wait title must be at most {MAX_DELEGATION_TITLE_CHARS} characters")
    );

    let boundary_title = "界".repeat(MAX_DELEGATION_TITLE_CHARS);
    let wait = state
        .create_delegation_wait(
            &format!("  {parent_session_id}  "),
            CreateDelegationWaitRequest {
                delegation_ids: vec![created.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some(format!("  {boundary_title}  ")),
            },
        )
        .expect("normalized parent id and boundary title should be accepted");
    assert_eq!(wait.wait.parent_session_id, parent_session_id);
    assert_eq!(wait.wait.title.as_deref(), Some(boundary_title.as_str()));
}

#[test]
fn delegation_wait_rejects_delegation_owned_by_another_parent() {
    let state = test_app_state();
    let owner_session_id = test_session_id(&state, Agent::Codex);
    let other_session_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &owner_session_id,
            CreateDelegationRequest {
                prompt: "Review wait ownership.".to_owned(),
                title: Some("Owned Delegation".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("delegation should be created");

    let err = match state.create_delegation_wait(
        &other_session_id,
        CreateDelegationWaitRequest {
            delegation_ids: vec![created.delegation.id.clone()],
            mode: DelegationWaitMode::All,
            title: None,
        },
    ) {
        Ok(_) => panic!("foreign delegation should be rejected"),
        Err(err) => err,
    };

    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        err.message,
        format!(
            "delegation `{}` does not belong to parent session `{other_session_id}`",
            created.delegation.id
        )
    );
}

#[test]
fn delegation_wait_rejects_archived_codex_parent() {
    let state = test_app_state();
    let parent_session_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_session_id,
            CreateDelegationRequest {
                prompt: "Review wait parent eligibility.".to_owned(),
                title: Some("Parent Eligibility".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("delegation should be created");

    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let parent_index = inner
            .find_session_index(&parent_session_id)
            .expect("parent should exist");
        inner.sessions[parent_index].session.codex_thread_state = Some(CodexThreadState::Archived);
    }

    let err = match state.create_delegation_wait(
        &parent_session_id,
        CreateDelegationWaitRequest {
            delegation_ids: vec![created.delegation.id.clone()],
            mode: DelegationWaitMode::All,
            title: None,
        },
    ) {
        Ok(_) => panic!("archived parent should reject delegation waits"),
        Err(err) => err,
    };

    assert_eq!(err.status, StatusCode::CONFLICT);
    assert_eq!(
        err.message,
        "delegation wait parent session is archived; unarchive it before scheduling a wait"
    );
}

#[test]
fn delegation_wait_consumes_without_queueing_when_parent_becomes_archived() {
    let state = test_app_state();
    let parent_session_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_session_id,
            CreateDelegationRequest {
                prompt: "Review wait parent archive race.".to_owned(),
                title: Some("Parent Archive Race".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("delegation should be created");
    let wait = state
        .create_delegation_wait(
            &parent_session_id,
            CreateDelegationWaitRequest {
                delegation_ids: vec![created.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Archived parent fan-in".to_owned()),
            },
        )
        .expect("wait should be scheduled");

    let mut delta_events = state.subscribe_delta_events();
    while delta_events.try_recv().is_ok() {}
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let parent_index = inner
            .find_session_index(&parent_session_id)
            .expect("parent should exist");
        inner.sessions[parent_index].session.codex_thread_state = Some(CodexThreadState::Archived);
        state.commit_locked(&mut inner).unwrap();
    }

    finish_delegation_child_with_assistant_text(
        &state,
        &created.delegation.child_session_id,
        "## Result\n\nStatus: completed\n\nSummary:\nParent archived before fan-in finished.",
    );
    state
        .refresh_delegation_for_child_session(&created.delegation.child_session_id)
        .expect("child completion should consume the wait");

    let inner = state.inner.lock().expect("state mutex poisoned");
    assert!(
        inner
            .delegation_waits
            .iter()
            .all(|record| record.id != wait.wait.id),
        "wait should be consumed instead of left pending"
    );
    let parent = inner
        .sessions
        .iter()
        .find(|record| record.session.id == parent_session_id)
        .expect("parent should exist");
    assert!(
        parent.queued_prompts.is_empty(),
        "archived parents should not receive stranded resume prompts"
    );
    drop(inner);

    let mut saw_parent_unavailable_consumption = false;
    while let Ok(payload) = delta_events.try_recv() {
        let event: DeltaEvent =
            serde_json::from_str(&payload).expect("delta event should deserialize");
        if let DeltaEvent::DelegationWaitConsumed {
            wait_id,
            parent_session_id: consumed_parent_session_id,
            reason,
            ..
        } = event
        {
            if wait_id == wait.wait.id {
                assert_eq!(consumed_parent_session_id, parent_session_id);
                assert_eq!(
                    reason,
                    DelegationWaitConsumedReason::ParentSessionUnavailable
                );
                saw_parent_unavailable_consumption = true;
            }
        }
    }
    assert!(
        saw_parent_unavailable_consumption,
        "archived-parent wait should publish a reasoned consumed delta"
    );
}

#[test]
fn delegation_wait_resume_prompt_is_capped_with_marker() {
    let oversized = "界".repeat(MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES);
    let prompt = limit_delegation_wait_resume_prompt(oversized);

    assert!(prompt.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES);
    assert!(prompt.ends_with(DELEGATION_WAIT_RESUME_TRUNCATED_MARKER));
}

#[test]
fn delegation_wait_missing_record_prompt_uses_resume_prompt_cap() {
    let state = test_app_state();
    let parent_session_id = test_session_id(&state, Agent::Codex);
    // Unit-test the cap directly with an oversized missing id; API validation
    // rejects ids this large before they can be persisted through normal routes.
    let wait = DelegationWaitRecord {
        id: "delegation-wait-missing-record-cap".to_owned(),
        parent_session_id,
        delegation_ids: vec!["x".repeat(MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES)],
        mode: DelegationWaitMode::All,
        created_at: stamp_now(),
        title: None,
    };

    let inner = state.inner.lock().expect("state mutex poisoned");
    let (prompt, attention_required) = delegation_wait_resume_prompt_locked(&inner, &wait)
        .expect("missing delegation records should resolve the wait");
    assert!(!attention_required);

    assert!(prompt.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES);
    assert!(prompt.ends_with(DELEGATION_WAIT_RESUME_TRUNCATED_MARKER));
}

#[test]
fn delegation_wait_dispatches_resume_prompt_to_idle_parent_runtime() {
    use super::prompt_delivery::{DeliveryWriter, HeldFence};
    let (mut state, input_rx) =
        test_app_state_with_delegation_codex_runtime("delegation-wait-parent-dispatch");
    let parent_session_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_session_id,
            CreateDelegationRequest {
                prompt: "Review the delegation fan-in loop.".to_owned(),
                title: Some("Independent Review".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("delegation should be created");

    match recv_within_guard(
        &input_rx,
        "delegation child prompt should be delivered first",
    )
    .expect("delegation child prompt should be delivered first")
    {
        CodexRuntimeCommand::Prompt {
            session_id,
            command,
        } => {
            assert_eq!(session_id, created.delegation.child_session_id);
            assert!(
                command
                    .prompt
                    .contains("Review the delegation fan-in loop.")
            );
        }
        _ => panic!("delegation should dispatch the child review prompt first"),
    }

    state
        .create_delegation_wait(
            &parent_session_id,
            CreateDelegationWaitRequest {
                delegation_ids: vec![created.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Act on independent review".to_owned()),
            },
        )
        .expect("wait should be scheduled");

    let writer = DeliveryWriter::attach(&mut state);
    finish_delegation_child_with_assistant_text(
        &state,
        &created.delegation.child_session_id,
        "## Result\n\nStatus: completed\n\nSummary:\nThe independent review is ready to act on.",
    );
    state
        .refresh_delegation_for_child_session(&created.delegation.child_session_id)
        .expect("child completion should resume the parent");

    writer.take(HeldFence::Durability).finish(Ok(()));
    assert!(input_rx.try_recv().is_err());
    writer.take(HeldFence::WriteAhead).finish(Ok(()));
    match recv_within_guard(&input_rx, "parent resume prompt should dispatch to runtime")
        .expect("parent resume prompt should dispatch to runtime")
    {
        CodexRuntimeCommand::Prompt {
            session_id,
            command,
        } => {
            assert_eq!(session_id, parent_session_id);
            assert!(command.prompt.contains("Act on independent review"));
            assert!(command.prompt.contains(&created.delegation.id));
            assert!(
                command
                    .prompt
                    .contains("The independent review is ready to act on.")
            );
        }
        _ => panic!("delegation wait should dispatch a parent resume prompt"),
    }

    let inner = state.inner.lock().expect("state mutex poisoned");
    assert!(inner.delegation_waits.is_empty());
    let parent = inner
        .sessions
        .iter()
        .find(|record| record.session.id == parent_session_id)
        .expect("parent should exist");
    assert_eq!(parent.session.status, SessionStatus::Active);
}

#[test]
fn stop_session_keeps_queued_work_idle_and_cancels_late_delegation_resume() {
    let (state, input_rx) =
        test_app_state_with_delegation_codex_runtime("delegation-wait-parent-stop");
    let parent_session_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_session_id,
            CreateDelegationRequest {
                prompt: "Review work that the parent may stop waiting for.".to_owned(),
                title: Some("Cancelable review".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("delegation should be created");

    match recv_within_guard(
        &input_rx,
        "delegation child prompt should be delivered first",
    )
    .expect("delegation child prompt should be delivered first")
    {
        CodexRuntimeCommand::Prompt { session_id, .. } => {
            assert_eq!(session_id, created.delegation.child_session_id);
        }
        _ => panic!("delegation should dispatch the child review prompt first"),
    }

    let wait = state
        .create_delegation_wait(
            &parent_session_id,
            CreateDelegationWaitRequest {
                delegation_ids: vec![created.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Canceled parent fan-in".to_owned()),
            },
        )
        .expect("wait should be scheduled");
    let mut delta_events = state.subscribe_delta_events();

    let runtime = state
        .shared_codex_runtime
        .lock()
        .expect("shared Codex runtime mutex poisoned")
        .as_ref()
        .expect("shared Codex runtime should be installed")
        .clone();
    runtime
        .sessions
        .lock()
        .expect("shared Codex session mutex poisoned")
        .insert(
            parent_session_id.clone(),
            SharedCodexSessionState {
                thread_id: Some("thread-parent-stop".to_owned()),
                turn_id: Some("turn-parent-stop".to_owned()),
                ..SharedCodexSessionState::default()
            },
        );
    runtime
        .thread_sessions
        .lock()
        .expect("shared Codex thread mutex poisoned")
        .insert("thread-parent-stop".to_owned(), parent_session_id.clone());

    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let parent_index = inner
            .find_session_index(&parent_session_id)
            .expect("parent should exist");
        let parent = inner
            .session_mut_by_index(parent_index)
            .expect("parent should exist");
        parent.runtime = SessionRuntime::Codex(CodexRuntimeHandle {
            runtime_id: runtime.runtime_id.clone(),
            input_tx: runtime.input_tx.clone(),
            process: runtime.process.clone(),
            shared_session: Some(SharedCodexSessionHandle {
                runtime: runtime.clone(),
                session_id: parent_session_id.clone(),
            }),
        });
        parent.session.status = SessionStatus::Active;
        queue_prompt_on_record(
            parent,
            PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: "queued-before-stop".to_owned(),
                timestamp: stamp_now(),
                text: "Do not run after Stop.".to_owned(),
                expanded_text: None,
                source: None,
            },
            Vec::new(),
        );
    }

    let stop_state = state.clone();
    let stop_parent_session_id = parent_session_id.clone();
    let stop_handle = std::thread::spawn(move || stop_state.stop_session(&stop_parent_session_id));
    match recv_within_guard(&input_rx, "parent interrupt should be delivered")
        .expect("parent interrupt should be delivered")
    {
        CodexRuntimeCommand::InterruptTurn { response_tx, .. } => {
            response_tx
                .send(Ok(()))
                .expect("stop acknowledgement should be accepted");
        }
        _ => panic!("expected the parent turn interrupt"),
    }
    let stopped = stop_handle
        .join()
        .expect("stop thread should join")
        .expect("stop should succeed");
    let stopped_parent = stopped
        .sessions
        .iter()
        .find(|session| session.id == parent_session_id)
        .expect("stopped parent should remain present");
    assert_eq!(stopped_parent.status, SessionStatus::Idle);
    assert!(matches!(
        input_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    let mut saw_stopped_wait = false;
    while let Ok(payload) = delta_events.try_recv() {
        let event: DeltaEvent =
            serde_json::from_str(&payload).expect("stop delta should deserialize");
        if matches!(
            event,
            DeltaEvent::DelegationWaitConsumed {
                wait_id,
                parent_session_id: delta_parent_session_id,
                reason: DelegationWaitConsumedReason::ParentSessionStopped,
                ..
            } if wait_id == wait.wait.id && delta_parent_session_id == parent_session_id
        ) {
            saw_stopped_wait = true;
        }
    }
    assert!(
        saw_stopped_wait,
        "Stop should publish why the wait was consumed"
    );

    finish_delegation_child_with_assistant_text(
        &state,
        &created.delegation.child_session_id,
        "## Result\n\nStatus: completed\n\nSummary:\nLate review result.",
    );
    state
        .refresh_delegation_for_child_session(&created.delegation.child_session_id)
        .expect("late child completion should reconcile without resuming the parent");

    assert!(matches!(
        input_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    let inner = state.inner.lock().expect("state mutex poisoned");
    assert!(
        inner
            .delegation_waits
            .iter()
            .all(|wait| wait.parent_session_id != parent_session_id),
        "Stop must consume waits that could later resume the parent"
    );
    let parent = inner
        .sessions
        .iter()
        .find(|record| record.session.id == parent_session_id)
        .expect("parent should remain present");
    assert_eq!(parent.session.status, SessionStatus::Idle);
    assert!(parent.orchestrator_auto_dispatch_blocked);
    assert_eq!(parent.queued_prompts.len(), 1);
    assert_eq!(parent.queued_prompts[0].source, QueuedPromptSource::User);
}

#[test]
fn delegation_wait_reconciles_after_restart_recovery() {
    let (temp_root, project_root, persistence_path, templates_path) = temp_delegation_state_paths();
    let parent_session_id;
    let delegation_id;
    let mailbox_id;
    {
        let state = boot_on_delegation_root(&temp_root, || {
            AppState::new_with_paths(
                project_root.to_string_lossy().into_owned(),
                persistence_path.clone(),
                templates_path.clone(),
            )
            .expect("state should boot")
        });
        install_delegation_codex_runtime(&state, "delegation-wait-restart-runtime");
        parent_session_id = test_session_id(&state, Agent::Codex);
        let created = state
            .create_read_only_delegation(
                &parent_session_id,
                CreateDelegationRequest {
                    prompt: "Run until restart recovery handles this delegation.".to_owned(),
                    title: Some("Restart Recovery Review".to_owned()),
                    cwd: None,
                    agent: Some(Agent::Codex),
                    model: None,
                    mode: Some(DelegationMode::Reviewer),
                    write_policy: Some(DelegationWritePolicy::ReadOnly),
                },
            )
            .expect("delegation should be created");
        delegation_id = created.delegation.id.clone();
        state
            .create_delegation_wait(
                &parent_session_id,
                CreateDelegationWaitRequest {
                    delegation_ids: vec![delegation_id.clone()],
                    mode: DelegationWaitMode::All,
                    title: Some("Restart fan-in".to_owned()),
                },
            )
            .expect("wait should be scheduled");
        let committed = state
            .mailbox_store
            .append(&MailboxAppendInput {
                sender_session_id: "session-restart-mailbox-sender".to_owned(),
                sender_name: "Restart sender".to_owned(),
                target_session_id: parent_session_id.clone(),
                target_name: "Delegation parent".to_owned(),
                body: "Unread mailbox work must precede the recovered wait.".to_owned(),
                idempotency_key: "delegation-wait-restart-mailbox".to_owned(),
                topic: Some("restart ordering".to_owned()),
                state_stamp: None,
            })
            .expect("mailbox body should commit before restart");
        mailbox_id = committed.mailbox_id.clone();
        state
            .mailbox_store
            .set_notification_state(&committed.message_id, "deliveredToIdleSession")
            .expect("the pre-crash wake should be recorded as delivered");
        {
            let mut inner = state.inner.lock().expect("state mutex poisoned");
            let parent_index = inner
                .find_session_index(&parent_session_id)
                .expect("parent should exist");
            inner.sessions[parent_index].orchestrator_auto_dispatch_blocked = true;
            state.commit_locked(&mut inner).unwrap();
        }
        state.shutdown_persist_blocking();
    }

    // Keep the wait row held throughout boot. A fast ACK must not be the
    // reason the recovered mailbox wake can take its earlier FIFO slot.
    let release = phase_sync::ReleaseGateOnDrop::new();
    let gate = release.gate();
    let (settled_tx, settled_rx) = mpsc::channel();
    TEST_QUEUED_PROMPT_FENCE_CLOCK.with(|slot| {
        *slot.borrow_mut() = Some(EngramBudgetClock::scripted());
    });
    TEST_QUEUED_PROMPT_SETTLEMENT_ENTRY.with(|slot| {
        *slot.borrow_mut() = Some(Arc::new(move || phase_sync::wait_for_gate(&gate, true)));
    });
    TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| {
        *slot.borrow_mut() = Some(Arc::new(move |phase| {
            if phase == "released" {
                let _ = settled_tx.send(());
            }
        }));
    });
    let restarted = boot_on_delegation_root(&temp_root, || {
        AppState::new_with_paths(
            project_root.to_string_lossy().into_owned(),
            persistence_path.clone(),
            templates_path.clone(),
        )
        .expect("state should reload")
    });
    {
        let inner = restarted.inner.lock().expect("state mutex poisoned");
        assert!(inner.delegation_waits.is_empty());
        let delegation = inner
            .delegations
            .iter()
            .find(|delegation| delegation.id == delegation_id)
            .expect("delegation should reload");
        assert_eq!(delegation.status, DelegationStatus::Failed);
        let parent = inner
            .sessions
            .iter()
            .find(|record| record.session.id == parent_session_id)
            .expect("parent should reload");
        assert_eq!(parent.queued_prompts.len(), 2);
        assert_eq!(parent.queued_prompts[0].source, QueuedPromptSource::Mailbox);
        let resume_prompt = &parent.queued_prompts[1];
        assert!(
            !parent.queued_prompt_durability_holds[&resume_prompt.pending_prompt.id].acknowledged
        );
        assert_eq!(resume_prompt.source, QueuedPromptSource::Orchestrator);
        assert!(resume_prompt.pending_prompt.text.contains("Restart fan-in"));
        assert!(resume_prompt.pending_prompt.text.contains(&delegation_id));
        assert!(
            resume_prompt
                .pending_prompt
                .text
                .contains("failed - Restart Recovery Review")
        );
    }

    release.release();
    phase_sync::receive(&settled_rx, "wait row settled after mailbox recovery");
    let (runtime, input_rx, _process) =
        test_shared_codex_runtime("delegation-wait-mailbox-order-runtime");
    install_single_wire_codex_fixture(&restarted, Some(runtime));
    {
        let mut inner = restarted.inner.lock().expect("state mutex poisoned");
        let parent_index = inner
            .find_session_index(&parent_session_id)
            .expect("parent should exist");
        inner.sessions[parent_index].orchestrator_auto_dispatch_blocked = false;
        restarted.commit_locked(&mut inner).unwrap();
    }
    restarted.dispatch_orphaned_workflow_prompts();
    match recv_within_guard(
        &input_rx,
        "workflow recovery should dispatch the mailbox wake first",
    )
    .expect("workflow recovery should dispatch the mailbox wake first")
    {
        CodexRuntimeCommand::Prompt { command, .. } => {
            assert!(command.prompt.contains(&mailbox_id));
            assert!(!command.prompt.contains("Restart fan-in"));
        }
        _ => panic!("expected a Codex mailbox wake"),
    }
    {
        let inner = restarted.inner.lock().expect("state mutex poisoned");
        let parent = inner
            .sessions
            .iter()
            .find(|record| record.session.id == parent_session_id)
            .expect("parent should reload");
        assert_eq!(parent.queued_prompts.len(), 1);
        assert_eq!(
            parent.queued_prompts[0].source,
            QueuedPromptSource::Orchestrator
        );
    }
    restarted.shutdown_persist_blocking();
    // The guarded root removes the project and the store with its last owner.
    drop(restarted);
}

#[test]
fn delegation_wait_reconciles_missing_parent_after_restart() {
    let (temp_root, project_root, persistence_path, templates_path) = temp_delegation_state_paths();
    let wait_id = "delegation-wait-restart-missing-parent".to_owned();
    {
        let state = boot_on_delegation_root(&temp_root, || {
            AppState::new_with_paths(
                project_root.to_string_lossy().into_owned(),
                persistence_path.clone(),
                templates_path.clone(),
            )
            .expect("state should boot")
        });
        {
            let mut inner = state.inner.lock().expect("state mutex poisoned");
            inner.delegation_waits.push(DelegationWaitRecord {
                id: wait_id.clone(),
                parent_session_id: "session-missing-parent".to_owned(),
                delegation_ids: vec!["delegation-stale-target".to_owned()],
                mode: DelegationWaitMode::All,
                created_at: stamp_now(),
                title: Some("Restart missing-parent fan-in".to_owned()),
            });
            state.commit_locked(&mut inner).unwrap();
        }
        state.shutdown_persist_blocking();
    }

    let restarted = boot_on_delegation_root(&temp_root, || {
        AppState::new_with_paths(
            project_root.to_string_lossy().into_owned(),
            persistence_path.clone(),
            templates_path.clone(),
        )
        .expect("state should reload")
    });
    let inner = restarted.inner.lock().expect("state mutex poisoned");
    assert!(
        inner
            .delegation_waits
            .iter()
            .all(|record| record.id != wait_id),
        "boot reconciliation should not retain waits whose parent is missing"
    );
    drop(inner);
    restarted.shutdown_persist_blocking();
    // The guarded root removes the project and the store with its last owner.
    drop(restarted);
}

#[test]
fn delegation_wait_reconciles_when_child_session_is_removed() {
    let (mut state, wake_rx) = test_app_state_with_delegation_codex_runtime("wait-parent");
    state.select_test_scripted_engram_budget_clock();
    let parent_session_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_session_id,
            CreateDelegationRequest {
                prompt: "This child will be removed before it finishes.".to_owned(),
                title: Some("Removed Child Review".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("delegation should be created");
    state
        .create_delegation_wait(
            &parent_session_id,
            CreateDelegationWaitRequest {
                delegation_ids: vec![created.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Removed child fan-in".to_owned()),
            },
        )
        .expect("wait should be scheduled");
    let writer = super::prompt_delivery::DeliveryWriter::attach(&mut state);

    state
        .kill_session(&created.delegation.child_session_id)
        .expect("child session removal should succeed");

    confirm_parent_wake(&writer, &wake_rx, &parent_session_id);
    let inner = state.inner.lock().expect("state mutex poisoned");
    assert!(inner.delegation_waits.is_empty());
    let delegation = inner
        .delegations
        .iter()
        .find(|delegation| delegation.id == created.delegation.id)
        .expect("delegation should remain as audit record");
    assert_eq!(delegation.status, DelegationStatus::Failed);
    let parent = inner
        .sessions
        .iter()
        .find(|record| record.session.id == parent_session_id)
        .expect("parent should exist");
    let resume_text = parent
        .session
        .messages
        .iter()
        .find_map(|message| match message {
            Message::Text {
                author: Author::You,
                text,
                ..
            } if text.contains("Removed child fan-in") => Some(text),
            _ => None,
        })
        .expect("parent should receive child-removal resume prompt");
    assert!(resume_text.contains(&created.delegation.id));
    assert!(resume_text.contains("delegation child session was removed"));

    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[test]
fn canceled_delegation_with_emitted_output_marks_findings_incomplete_instead_of_none() {
    let find_fan_in_prompt = |state: &AppState, parent_id: &str, title: &str| -> String {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let parent = inner
            .sessions
            .iter()
            .find(|record| record.session.id == parent_id)
            .expect("parent session should exist");
        parent
            .session
            .messages
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::Text {
                    author: Author::You,
                    text,
                    ..
                } if text.contains(title) => Some(text.clone()),
                _ => None,
            })
            .or_else(|| {
                parent
                    .queued_prompts
                    .iter()
                    .rev()
                    .map(|queued| queued.pending_prompt.text.clone())
                    .find(|text| text.contains(title))
            })
            .unwrap_or_else(|| panic!("parent should receive fan-in prompt `{title}`"))
    };

    // Case 1: Stop-conflict cancellation after an Explorer already emitted a
    // High finding packet must mark findings incomplete in compact results and
    // fan-in while the original output remains retrievable (never Findings: None),
    // and must also report originalOutputUnavailable after child deletion.
    let state = test_app_state();
    install_delegation_codex_runtime(&state, "cancel-stop-conflict-explorer");
    let parent_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_id,
            CreateDelegationRequest {
                prompt: "Inspect cancellation findings.".to_owned(),
                title: Some("Stop-conflict canceled explorer".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("explorer delegation should be created");
    state
        .create_delegation_wait(
            &parent_id,
            CreateDelegationWaitRequest {
                delegation_ids: vec![created.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Canceled explorer fan-in".to_owned()),
            },
        )
        .expect("wait should be scheduled");

    let high_packet = "## Result\n\nStatus: completed\n\nSummary:\nFound one High issue before stop.\n\nFindings:\n- **High · `src/lib.rs:42` — Unchecked cancellation drops finding.**\n\nChanged files:\n- None";
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&created.delegation.child_session_id)
            .expect("child session should exist");
        let msg_id = inner.next_message_id();
        let child = inner
            .session_mut_by_index(child_index)
            .expect("child session should be mutable");
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: msg_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: high_packet.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        // Simulate an in-progress stop on the live child runtime so
        // cancel_delegation takes the stop-conflict path without appending a
        // trailing stop marker over the emitted packet.
        child.session.status = SessionStatus::Stopping;
        child.runtime_stop_in_progress = true;
    }

    let canceled = state
        .cancel_delegation(&parent_id, &created.delegation.id)
        .expect("cancel_delegation should settle on stop conflict");
    assert_eq!(canceled.delegation.status, DelegationStatus::Canceled);
    let cancel_result = canceled
        .delegation
        .result
        .as_ref()
        .expect("canceled delegation should include compact result");
    assert_eq!(cancel_result.status, DelegationStatus::Canceled);
    assert_eq!(cancel_result.findings_incomplete, Some(true));
    assert_eq!(cancel_result.original_output_unavailable, None);

    let compact = state
        .get_delegation_result(&parent_id, &created.delegation.id)
        .expect("compact result should be readable");
    assert_eq!(compact.result.status, DelegationStatus::Canceled);
    assert_eq!(compact.result.findings_incomplete, Some(true));
    assert_eq!(compact.result.original_output_unavailable, None);

    let raw = state
        .get_delegation_result_output(&parent_id, &created.delegation.id, 0, 4096)
        .expect("paged original output should remain readable");
    assert!(!raw.summary_fallback);
    assert!(raw.complete);
    assert_eq!(raw.output, high_packet);

    let fan_in_prompt = find_fan_in_prompt(&state, &parent_id, "Canceled explorer fan-in");
    assert!(
        fan_in_prompt
            .contains("- Findings incomplete. Read the original with `termal_get_session_result`"),
        "fan-in must direct reader to the retrievable original output: {fan_in_prompt}"
    );
    assert!(
        !fan_in_prompt.contains("Findings:\n- None"),
        "fan-in must never report Findings: None while original output contains findings: {fan_in_prompt}"
    );

    // Deleting the canceled child later must project both flags on compact reads
    // and replace the live paging locator with unavailability disclosure.
    state
        .kill_session(&created.delegation.child_session_id)
        .expect("child deletion should succeed");
    let after_delete = state
        .get_delegation_result(&parent_id, &created.delegation.id)
        .expect("compact result should remain readable after child deletion");
    assert_eq!(after_delete.result.findings_incomplete, Some(true));
    assert_eq!(after_delete.result.original_output_unavailable, Some(true));
    state
        .create_delegation_wait(
            &parent_id,
            CreateDelegationWaitRequest {
                delegation_ids: vec![created.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Canceled deleted explorer fan-in".to_owned()),
            },
        )
        .expect("post-delete wait should fan in immediately");
    let deleted_section =
        find_fan_in_prompt(&state, &parent_id, "Canceled deleted explorer fan-in");
    assert!(deleted_section.contains("The original child transcript is unavailable on the host"));
    assert!(!deleted_section.contains("Findings:\n- None"));
    assert!(!deleted_section.contains("For full output add"));

    // Case 2: Successful (non-conflict) cancellation after an Explorer emitted
    // a High finding appends the host stop marker. Paged output keeps the stop
    // boundary, while compact notes and fan-in must mark findings incomplete
    // and direct the reader to the child session transcript instead of only
    // pointing to the stop-marker page.
    let normal = state
        .create_read_only_delegation(
            &parent_id,
            CreateDelegationRequest {
                prompt: "Inspect before normal cancel.".to_owned(),
                title: Some("Normal canceled explorer".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("normal explorer should be created");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&normal.delegation.child_session_id)
            .expect("normal child should exist");
        let msg_id = inner.next_message_id();
        let child = inner
            .session_mut_by_index(child_index)
            .expect("normal child should be mutable");
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: msg_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: high_packet.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
    }
    let normal_canceled = state
        .cancel_delegation(&parent_id, &normal.delegation.id)
        .expect("normal cancel_delegation should succeed");
    assert_eq!(
        normal_canceled.delegation.status,
        DelegationStatus::Canceled
    );
    let normal_result = normal_canceled
        .delegation
        .result
        .as_ref()
        .expect("normal canceled result");
    assert_eq!(normal_result.findings_incomplete, Some(true));
    assert_eq!(normal_result.original_output_unavailable, None);
    assert!(
        normal_result
            .notes
            .iter()
            .any(|note| note.contains(&normal.delegation.child_session_id)
                && note.contains("Pre-stop assistant output")),
        "compact notes should direct caller to child transcript when stop marker masks pre-stop findings: {:?}",
        normal_result.notes
    );
    let normal_raw = state
        .get_delegation_result_output(&parent_id, &normal.delegation.id, 0, 4096)
        .expect("normal canceled paged output should keep stop boundary");
    assert_eq!(normal_raw.output, SESSION_STOPPED_BY_USER_MESSAGE);
    assert!(!normal_raw.summary_fallback);
    state
        .create_delegation_wait(
            &parent_id,
            CreateDelegationWaitRequest {
                delegation_ids: vec![normal.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Normal canceled explorer fan-in".to_owned()),
            },
        )
        .expect("normal canceled wait should fan in immediately");
    let normal_fan_in = find_fan_in_prompt(&state, &parent_id, "Normal canceled explorer fan-in");
    assert!(
        normal_fan_in.contains("Pre-stop assistant output may exist before the host stop marker")
            && normal_fan_in.contains(&normal.delegation.child_session_id),
        "fan-in should direct reader to child transcript when stop marker masks pre-stop findings: {normal_fan_in}"
    );
    assert!(!normal_fan_in.contains("Findings:\n- None"));
    assert!(!normal_fan_in.contains("For full output add"));

    // The stop-marker note is projected dynamically at read time rather than
    // persisted: once findingsIncomplete is stripped to simulate a legacy
    // pre-Wave-9 direct-canceled record, read-time projection switches to
    // unconfirmed-attribution guidance with summary fallback, and deleting the
    // child suppresses the history pointer so no stale child locator remains.
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let record = inner
            .delegations
            .iter_mut()
            .find(|record| record.id == normal.delegation.id)
            .expect("normal canceled record should exist");
        let stored_result = record.result.as_mut().expect("stored result");
        assert!(
            stored_result.notes.is_empty(),
            "stop-marker guidance must not be persisted on the stored record"
        );
        record.attempt.failed_without_output = false;
        stored_result.findings_incomplete = None;
    }
    let legacy_masked = state
        .get_delegation_result(&parent_id, &normal.delegation.id)
        .expect("legacy stop-marker-masked record should be readable");
    assert_eq!(legacy_masked.result.findings_incomplete, Some(true));
    assert_eq!(legacy_masked.result.original_output_unavailable, Some(true));
    assert!(
        legacy_masked.result.notes.iter().any(|note| note
            .contains(&normal.delegation.child_session_id)
            && note.contains("Current-attempt attribution is unconfirmed")
            && note.contains("summaryFallback: true")
            && note.contains("transcript history with unconfirmed attempt attribution")),
        "legacy stop-marker-masked compact read should project unconfirmed-attribution history guidance: {:?}",
        legacy_masked.result.notes
    );
    let legacy_masked_raw = state
        .get_delegation_result_output(&parent_id, &normal.delegation.id, 0, 4096)
        .expect("legacy stop-marker-masked output should return summary fallback");
    assert!(legacy_masked_raw.summary_fallback);
    assert_eq!(legacy_masked_raw.output, legacy_masked.result.summary);
    state
        .kill_session(&normal.delegation.child_session_id)
        .expect("deleting normally canceled child should succeed");
    let after_normal_delete = state
        .get_delegation_result(&parent_id, &normal.delegation.id)
        .expect("compact result should remain readable after deleting normally canceled child");
    assert_eq!(after_normal_delete.result.findings_incomplete, Some(true));
    assert_eq!(
        after_normal_delete.result.original_output_unavailable,
        Some(true)
    );
    assert!(
        after_normal_delete.result.notes.is_empty(),
        "deleting the canceled child must suppress the stale stop-marker note: {:?}",
        after_normal_delete.result.notes
    );

    // Case 5: Cold canceled Explorer fan-in must remain zero-hydration while
    // warning that paged output may stop at the host cancellation marker and
    // naming the child session for pre-stop inspection.
    let cold_state = test_app_state();
    install_delegation_codex_runtime(&cold_state, "cancel-cold-explorer");
    let cold_parent = test_session_id(&cold_state, Agent::Codex);
    let cold_created = cold_state
        .create_read_only_delegation(
            &cold_parent,
            CreateDelegationRequest {
                prompt: "Inspect before cold cancel.".to_owned(),
                title: Some("Cold canceled explorer".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("cold explorer should be created");
    {
        let mut inner = cold_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&cold_created.delegation.child_session_id)
            .expect("cold child should exist");
        for step in 0..SESSION_IN_MEMORY_MESSAGE_LIMIT {
            let msg_id = inner.next_message_id();
            let child = inner
                .session_mut_by_index(child_index)
                .expect("cold child should be mutable");
            push_message_on_record(
                child,
                Message::Text {
                    attachments: Vec::new(),
                    id: msg_id,
                    timestamp: stamp_now(),
                    author: Author::Assistant,
                    text: if step + 1 == SESSION_IN_MEMORY_MESSAGE_LIMIT {
                        high_packet.to_owned()
                    } else {
                        format!("Pre-stop progress line {step}.")
                    },
                    expanded_text: None,
                    source: None,
                },
            );
        }
    }
    let cold_canceled = cold_state
        .cancel_delegation(&cold_parent, &cold_created.delegation.id)
        .expect("cold explorer cancel should succeed");
    assert_eq!(cold_canceled.delegation.status, DelegationStatus::Canceled);
    {
        let mut inner = cold_state.inner.lock().expect("state mutex poisoned");
        inner.finish_body_sequence_commits();
        persist_state(cold_state.persistence_path.as_ref(), &inner)
            .expect("cold state should persist before trim");
        let watermark = inner.last_mutation_stamp;
        let ids = inner
            .sessions
            .iter()
            .map(|record| record.session.id.clone())
            .collect::<Vec<_>>();
        inner.trim_persisted_session_tails(watermark, &ids);
        let cold_child = inner
            .sessions
            .iter()
            .find(|record| record.session.id == cold_created.delegation.child_session_id)
            .expect("cold child should exist");
        assert!(
            cold_child.session.messages.len() < SESSION_IN_MEMORY_MESSAGE_LIMIT,
            "canceled child should be trimmed cold before fan-in"
        );
    }
    cold_state
        .create_delegation_wait(
            &cold_parent,
            CreateDelegationWaitRequest {
                delegation_ids: vec![cold_created.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Cold canceled explorer fan-in".to_owned()),
            },
        )
        .expect("cold canceled wait should fan in immediately");
    {
        let inner = cold_state.inner.lock().expect("state mutex poisoned");
        let cold_child = inner
            .sessions
            .iter()
            .find(|record| record.session.id == cold_created.delegation.child_session_id)
            .expect("cold child should exist");
        assert!(
            cold_child.session.messages.len() < SESSION_IN_MEMORY_MESSAGE_LIMIT,
            "cold fan-in must not hydrate the canceled child transcript"
        );
    }
    let cold_fan_in =
        find_fan_in_prompt(&cold_state, &cold_parent, "Cold canceled explorer fan-in");
    assert!(
        cold_fan_in.contains("cold transcript")
            && cold_fan_in.contains("host cancellation marker")
            && cold_fan_in.contains(&cold_created.delegation.child_session_id)
            && cold_fan_in.contains("summaryFallback: true"),
        "cold canceled fan-in must warn about both cancellation marker and cold summary fallback: {cold_fan_in}"
    );
    assert!(!cold_fan_in.contains("Findings:\n- None"));

    let cold_compact = cold_state
        .get_delegation_result(&cold_parent, &cold_created.delegation.id)
        .expect("cold canceled compact result should be readable");
    assert_eq!(cold_compact.result.findings_incomplete, Some(true));
    assert_eq!(cold_compact.result.original_output_unavailable, None);
    assert!(
        cold_compact
            .result
            .notes
            .iter()
            .any(|note| note.contains("cold transcript")
                && note.contains("host cancellation marker")
                && note.contains(&cold_created.delegation.child_session_id)
                && note.contains("summaryFallback: true")),
        "cold canceled compact read must project conditional stop-marker and cold-fallback guidance without hydrating: {:?}",
        cold_compact.result.notes
    );
    {
        let inner = cold_state.inner.lock().expect("state mutex poisoned");
        let cold_child = inner
            .sessions
            .iter()
            .find(|record| record.session.id == cold_created.delegation.child_session_id)
            .expect("cold child should exist");
        assert!(
            cold_child.session.messages.len() < SESSION_IN_MEMORY_MESSAGE_LIMIT,
            "cold compact read must not hydrate the canceled child transcript"
        );
    }

    // Cold legacy direct-canceled Explorer (findingsIncomplete: None, both
    // private provenance flags false) must stay summary-only without hydrating
    // the cold child transcript, while pointing separately to the child session
    // as transcript history with unconfirmed attempt attribution.
    {
        let mut inner = cold_state.inner.lock().expect("state mutex poisoned");
        let record = inner
            .delegations
            .iter_mut()
            .find(|record| record.id == cold_created.delegation.id)
            .expect("cold delegation should exist");
        record.attempt.failed_without_output = false;
        record.attempt.original_output_unavailable = false;
        record
            .result
            .as_mut()
            .expect("cold result")
            .findings_incomplete = None;
    }
    let cold_legacy_compact = cold_state
        .get_delegation_result(&cold_parent, &cold_created.delegation.id)
        .expect("cold legacy canceled compact result should be readable");
    assert_eq!(cold_legacy_compact.result.findings_incomplete, Some(true));
    assert_eq!(
        cold_legacy_compact.result.original_output_unavailable,
        Some(true)
    );
    assert!(
        cold_legacy_compact.result.notes.iter().any(|note| note
            .contains("Current-attempt attribution is unconfirmed")
            && note.contains("summaryFallback: true")
            && note.contains(&cold_created.delegation.child_session_id)
            && note.contains("transcript history with unconfirmed attempt attribution")),
        "cold legacy canceled compact read must report unconfirmed attribution and point separately to child history: {:?}",
        cold_legacy_compact.result.notes
    );
    let cold_legacy_raw = cold_state
        .get_delegation_result_output(&cold_parent, &cold_created.delegation.id, 0, 4096)
        .expect("cold legacy canceled output must return summary fallback");
    assert!(cold_legacy_raw.summary_fallback);
    assert_eq!(cold_legacy_raw.output, cold_legacy_compact.result.summary);
    assert!(
        !cold_legacy_raw
            .output
            .contains("Unchecked cancellation drops finding")
    );
    cold_state
        .create_delegation_wait(
            &cold_parent,
            CreateDelegationWaitRequest {
                delegation_ids: vec![cold_created.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Cold legacy canceled explorer fan-in".to_owned()),
            },
        )
        .expect("cold legacy canceled wait should fan in immediately");
    let cold_legacy_fan_in = find_fan_in_prompt(
        &cold_state,
        &cold_parent,
        "Cold legacy canceled explorer fan-in",
    );
    assert!(
        cold_legacy_fan_in.contains("Current-attempt attribution is unconfirmed")
            && cold_legacy_fan_in.contains("summaryFallback: true")
            && cold_legacy_fan_in.contains(&cold_created.delegation.child_session_id)
            && cold_legacy_fan_in
                .contains("transcript history with unconfirmed attempt attribution"),
        "cold legacy canceled fan-in must warn about unconfirmed attribution and point separately to child history: {cold_legacy_fan_in}"
    );
    assert!(!cold_legacy_fan_in.contains("For full output add"));
    assert!(!cold_legacy_fan_in.contains("Findings:\n- None"));
    {
        let mut inner = cold_state.inner.lock().expect("state mutex poisoned");
        let cold_child = inner
            .sessions
            .iter()
            .find(|record| record.session.id == cold_created.delegation.child_session_id)
            .expect("cold child should exist");
        assert!(
            cold_child.session.messages.len() < SESSION_IN_MEMORY_MESSAGE_LIMIT,
            "cold legacy reads must not hydrate the canceled child transcript"
        );
        let record = inner
            .delegations
            .iter_mut()
            .find(|record| record.id == cold_created.delegation.id)
            .expect("cold delegation should exist");
        record
            .result
            .as_mut()
            .expect("cold result")
            .findings_incomplete = Some(true);
    }

    // Case 6: A clipped resident tail (full 64-message tail resident with
    // message_start_index > 0 and earlier finding pushed past the tail) ending
    // in the host stop marker must still classify as StopMarkerMasked in both
    // compact reads and fan-in.
    {
        let mut inner = cold_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&cold_created.delegation.child_session_id)
            .expect("cold child should exist");
        let mut tail_messages = Vec::with_capacity(SESSION_IN_MEMORY_MESSAGE_LIMIT);
        for step in 0..(SESSION_IN_MEMORY_MESSAGE_LIMIT - 1) {
            let cmd_id = inner.next_message_id();
            tail_messages.push(Message::Command {
                id: cmd_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                command: format!("echo clipped-step-{step}"),
                command_language: Some("shell".to_owned()),
                output: format!("clipped-step-{step}"),
                output_language: Some("text".to_owned()),
                status: CommandStatus::Success,
            });
        }
        let stop_id = inner.next_message_id();
        tail_messages.push(Message::Text {
            attachments: Vec::new(),
            id: stop_id,
            timestamp: stamp_now(),
            author: Author::Assistant,
            text: SESSION_STOPPED_BY_USER_MESSAGE.to_owned(),
            expanded_text: None,
            source: None,
        });
        let child = inner
            .session_mut_by_index(child_index)
            .expect("cold child should be mutable");
        child.session.messages = tail_messages.into();
        child.message_start_index = 4;
    }
    let clipped_compact = cold_state
        .get_delegation_result(&cold_parent, &cold_created.delegation.id)
        .expect("clipped resident canceled compact result should be readable");
    assert_eq!(clipped_compact.result.findings_incomplete, Some(true));
    assert_eq!(clipped_compact.result.original_output_unavailable, None);
    assert!(
        clipped_compact.result.notes.iter().any(|note| note
            .contains("Pre-stop assistant output may exist before the host stop marker")
            && note.contains(&cold_created.delegation.child_session_id)),
        "clipped resident tail ending in stop marker must project stop-marker guidance: {:?}",
        clipped_compact.result.notes
    );
    cold_state
        .create_delegation_wait(
            &cold_parent,
            CreateDelegationWaitRequest {
                delegation_ids: vec![cold_created.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Clipped canceled explorer fan-in".to_owned()),
            },
        )
        .expect("clipped canceled wait should fan in immediately");
    let clipped_fan_in = find_fan_in_prompt(
        &cold_state,
        &cold_parent,
        "Clipped canceled explorer fan-in",
    );
    assert!(
        clipped_fan_in.contains("Pre-stop assistant output may exist before the host stop marker")
            && clipped_fan_in.contains(&cold_created.delegation.child_session_id),
        "clipped resident tail fan-in must not direct reader to a stop-marker page as full original: {clipped_fan_in}"
    );
    assert!(!clipped_fan_in.contains("For full output add"));
    let _ = fs::remove_file(cold_state.persistence_path.as_path());

    // Case 3: Canceling an Explorer before it emitted any non-stop assistant
    // output confirms no output and does not set findingsIncomplete: true.
    let quiet = state
        .create_read_only_delegation(
            &parent_id,
            CreateDelegationRequest {
                prompt: "Wait quietly.".to_owned(),
                title: Some("Quiet canceled explorer".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("quiet explorer should be created");
    let quiet_canceled = state
        .cancel_delegation(&parent_id, &quiet.delegation.id)
        .expect("quiet explorer cancel should succeed");
    assert_eq!(quiet_canceled.delegation.status, DelegationStatus::Canceled);
    let quiet_result = quiet_canceled
        .delegation
        .result
        .as_ref()
        .expect("quiet canceled result");
    assert_eq!(quiet_result.findings_incomplete, Some(false));
    assert!(quiet_result.notes.is_empty());

    // Case 4: Legacy persisted Canceled Explorer record (findingsIncomplete: None,
    // failed_without_output: false) fails closed at compact read without mutating
    // the stored record.
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let record = inner
            .delegations
            .iter_mut()
            .find(|record| record.id == quiet.delegation.id)
            .expect("quiet record should exist");
        record.attempt.failed_without_output = false;
        record.result.as_mut().expect("result").findings_incomplete = None;
    }
    let legacy = state
        .get_delegation_result(&parent_id, &quiet.delegation.id)
        .expect("legacy canceled record should be readable");
    assert_eq!(legacy.result.findings_incomplete, Some(true));
    {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let record = inner
            .delegations
            .iter()
            .find(|record| record.id == quiet.delegation.id)
            .expect("quiet record should exist");
        assert_eq!(
            record
                .result
                .as_ref()
                .expect("stored result")
                .findings_incomplete,
            None,
            "legacy read-boundary projection must not mutate the stored record"
        );
    }

    // Case 4b: Ordinary pre-Wave-9 legacy direct-canceled Explorer whose warm
    // child transcript retains a High finding (findingsIncomplete: None, both
    // private provenance flags false) must report incomplete findings + summary
    // fallback while pointing separately to the intact child session as
    // transcript history with unconfirmed attempt attribution, and drop that
    // history pointer once the child session is deleted.
    let legacy_high_created = state
        .create_read_only_delegation(
            &parent_id,
            CreateDelegationRequest {
                prompt: "Explore auth checks before legacy direct cancel.".to_owned(),
                title: Some("Legacy direct-canceled explorer with High".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("legacy High explorer should be created");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&legacy_high_created.delegation.child_session_id)
            .expect("legacy High child should exist");
        let message_id = inner.next_message_id();
        let child = inner
            .session_mut_by_index(child_index)
            .expect("legacy High child should be mutable");
        child.session.status = SessionStatus::Stopping;
        child.runtime_stop_in_progress = true;
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: message_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: high_packet.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
    }
    let confirmed_high_cancel = state
        .cancel_delegation(&parent_id, &legacy_high_created.delegation.id)
        .expect("stop-conflict cancel on explorer with High should succeed");
    assert_eq!(
        confirmed_high_cancel.delegation.status,
        DelegationStatus::Canceled
    );
    let confirmed_high_raw = state
        .get_delegation_result_output(&parent_id, &legacy_high_created.delegation.id, 0, 4096)
        .expect("confirmed current-attempt cancel should keep exact paged output");
    assert!(!confirmed_high_raw.summary_fallback);
    assert_eq!(confirmed_high_raw.output, high_packet);

    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let record = inner
            .delegations
            .iter_mut()
            .find(|record| record.id == legacy_high_created.delegation.id)
            .expect("legacy High record should exist");
        record.attempt.failed_without_output = false;
        record.attempt.original_output_unavailable = false;
        let result = record.result.as_mut().expect("legacy High result");
        result.summary = "Delegation canceled.".to_owned();
        result.findings_incomplete = None;
    }
    let legacy_high_compact = state
        .get_delegation_result(&parent_id, &legacy_high_created.delegation.id)
        .expect("legacy High canceled compact result should be readable");
    assert_eq!(legacy_high_compact.result.findings_incomplete, Some(true));
    assert_eq!(
        legacy_high_compact.result.original_output_unavailable,
        Some(true)
    );
    assert!(
        legacy_high_compact.result.notes.iter().any(|note| note
            .contains("Current-attempt attribution is unconfirmed")
            && note.contains("summaryFallback: true")
            && note.contains(&legacy_high_created.delegation.child_session_id)
            && note.contains("transcript history with unconfirmed attempt attribution")),
        "legacy High direct-canceled compact read must point separately to intact child history: {:?}",
        legacy_high_compact.result.notes
    );
    let legacy_high_raw = state
        .get_delegation_result_output(&parent_id, &legacy_high_created.delegation.id, 0, 4096)
        .expect("legacy High canceled output must return summary fallback");
    assert!(legacy_high_raw.summary_fallback);
    assert_eq!(legacy_high_raw.output, "Delegation canceled.");
    assert!(
        !legacy_high_raw
            .output
            .contains("Unchecked cancellation drops finding")
    );
    state
        .create_delegation_wait(
            &parent_id,
            CreateDelegationWaitRequest {
                delegation_ids: vec![legacy_high_created.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Legacy direct-canceled High fan-in".to_owned()),
            },
        )
        .expect("legacy High canceled wait should fan in immediately");
    let legacy_high_fan_in =
        find_fan_in_prompt(&state, &parent_id, "Legacy direct-canceled High fan-in");
    assert!(
        legacy_high_fan_in.contains("Current-attempt attribution is unconfirmed")
            && legacy_high_fan_in.contains("summaryFallback: true")
            && legacy_high_fan_in.contains(&legacy_high_created.delegation.child_session_id)
            && legacy_high_fan_in
                .contains("transcript history with unconfirmed attempt attribution"),
        "legacy High direct-canceled fan-in must report unconfirmed attribution and point separately to child history: {legacy_high_fan_in}"
    );
    assert!(!legacy_high_fan_in.contains("For full output add"));
    assert!(!legacy_high_fan_in.contains("Findings:\n- None"));
    {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let child = inner
            .sessions
            .iter()
            .find(|record| record.session.id == legacy_high_created.delegation.child_session_id)
            .expect("legacy High child transcript must remain preserved on host");
        assert!(
            child.session.messages.iter().any(|message| matches!(
                message,
                Message::Text { text, .. } if text == high_packet
            )),
            "legacy High child transcript must retain its original High packet"
        );
        let record = inner
            .delegations
            .iter()
            .find(|record| record.id == legacy_high_created.delegation.id)
            .expect("legacy High record should exist");
        assert_eq!(
            record
                .result
                .as_ref()
                .expect("stored legacy High result")
                .findings_incomplete,
            None,
            "legacy unconfirmed-attribution projection must not mutate stored record"
        );
    }
    state
        .kill_session(&legacy_high_created.delegation.child_session_id)
        .expect("deleting legacy High child session should succeed");
    let legacy_high_deleted = state
        .get_delegation_result(&parent_id, &legacy_high_created.delegation.id)
        .expect("deleted legacy High compact result should remain readable");
    assert_eq!(legacy_high_deleted.result.findings_incomplete, Some(true));
    assert_eq!(
        legacy_high_deleted.result.original_output_unavailable,
        Some(true)
    );
    assert!(
        !legacy_high_deleted
            .result
            .notes
            .iter()
            .any(|note| note.contains("remains available on the host")),
        "deleted legacy High child must not retain a stale history pointer: {:?}",
        legacy_high_deleted.result.notes
    );

    // Case 7: Canceling an unstarted Explorer follow-up (both by removing its
    // last queued prompt and via cancel_delegation while awaiting first turn)
    // must not attribute Attempt 1's High finding packet to the canceled
    // attempt in compact results, fan-in, or paged output.
    for cancel_via_queue_removal in [true, false] {
        let followup_created = state
            .create_read_only_delegation(
                &parent_id,
                CreateDelegationRequest {
                    prompt: "Initial attempt that finds a High issue.".to_owned(),
                    title: Some(if cancel_via_queue_removal {
                        "Unstarted followup queue-canceled explorer".to_owned()
                    } else {
                        "Unstarted followup direct-canceled explorer".to_owned()
                    }),
                    cwd: None,
                    agent: Some(Agent::Codex),
                    model: None,
                    mode: Some(DelegationMode::Explorer),
                    write_policy: Some(DelegationWritePolicy::ReadOnly),
                },
            )
            .expect("followup explorer should be created");
        finish_delegation_child_with_assistant_text(
            &state,
            &followup_created.delegation.child_session_id,
            high_packet,
        );
        let attempt_1 = state
            .get_delegation_result(&parent_id, &followup_created.delegation.id)
            .expect("attempt 1 should complete with its High finding");
        assert_eq!(attempt_1.result.status, DelegationStatus::Completed);
        assert_eq!(attempt_1.result.findings_incomplete, Some(true));
        let attempt_1_raw = state
            .get_delegation_result_output(&parent_id, &followup_created.delegation.id, 0, 4096)
            .expect("attempt 1 original output should be readable");
        assert!(!attempt_1_raw.summary_fallback);
        assert_eq!(attempt_1_raw.output, high_packet);

        let queued_prompt_id = "followup-unstarted-prompt".to_owned();
        {
            let mut inner = state.inner.lock().expect("state mutex poisoned");
            let delegation_index = inner
                .find_delegation_index(&followup_created.delegation.id)
                .expect("followup delegation should exist");
            rearm_terminal_delegation_for_followup_locked(&mut inner, delegation_index);
            inner.delegations[delegation_index].queued_followup_prompt_id =
                Some(queued_prompt_id.clone());
            let child_index = inner
                .find_session_index(&followup_created.delegation.child_session_id)
                .expect("followup child should exist");
            let child = inner
                .session_mut_by_index(child_index)
                .expect("followup child should be mutable");
            child.session.status = SessionStatus::Idle;
            child.queued_prompts.push_back(QueuedPromptRecord {
                engram_ordinary_handoff: false,
                promoted_message_index: None,
                promotion_disposition_known: true,
                engram_waiting: false,
                engram_bind: None,
                engram_evaluate: None,
                engram_interrupted: false,
                source: QueuedPromptSource::User,
                attachments: Vec::new(),
                pending_prompt: PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    id: queued_prompt_id.clone(),
                    attachments: Vec::new(),
                    timestamp: stamp_now(),
                    text: "Queued follow-up that never starts.".to_owned(),
                    expanded_text: None,
                    source: None,
                },
            });
            if cancel_via_queue_removal {
                child.queued_prompts.clear();
                let delta = reconcile_removed_followup_prompt_locked(
                    &mut inner,
                    &followup_created.delegation.child_session_id,
                    &queued_prompt_id,
                )
                .expect("removing last queued follow-up prompt should cancel delegation");
                assert!(matches!(delta, DelegationLifecycleDelta::Canceled { .. }));
            }
        }
        if !cancel_via_queue_removal {
            let direct_cancel = state
                .cancel_delegation(&parent_id, &followup_created.delegation.id)
                .expect("canceling unstarted follow-up should succeed");
            assert_eq!(direct_cancel.delegation.status, DelegationStatus::Canceled);
        }

        let canceled_compact = state
            .get_delegation_result(&parent_id, &followup_created.delegation.id)
            .expect("canceled unstarted follow-up compact result should be readable");
        assert_eq!(canceled_compact.result.status, DelegationStatus::Canceled);
        assert_eq!(canceled_compact.result.findings_incomplete, Some(false));
        assert_eq!(
            canceled_compact.result.original_output_unavailable,
            Some(true)
        );
        assert!(canceled_compact.result.notes.is_empty());

        let canceled_raw = state
            .get_delegation_result_output(&parent_id, &followup_created.delegation.id, 0, 4096)
            .expect("canceled unstarted follow-up output should return summary fallback");
        assert!(canceled_raw.summary_fallback);
        assert_eq!(canceled_raw.output, canceled_compact.result.summary);
        assert!(
            !canceled_raw
                .output
                .contains("Unchecked cancellation drops finding")
        );

        let wait_title = if cancel_via_queue_removal {
            "Unstarted followup queue-canceled fan-in"
        } else {
            "Unstarted followup direct-canceled fan-in"
        };
        state
            .create_delegation_wait(
                &parent_id,
                CreateDelegationWaitRequest {
                    delegation_ids: vec![followup_created.delegation.id.clone()],
                    mode: DelegationWaitMode::All,
                    title: Some(wait_title.to_owned()),
                },
            )
            .expect("unstarted follow-up wait should fan in immediately");
        let fan_in = find_fan_in_prompt(&state, &parent_id, wait_title);
        assert!(
            fan_in.contains(
                "Original child output is unavailable on the host (summary fallback only)."
            )
        );
        assert!(!fan_in.contains("For full output add"));
        assert!(!fan_in.contains("Findings incomplete"));

        if cancel_via_queue_removal {
            // Warm resident simulation of a legacy pre-upgrade persisted record
            // whose unstarted follow-up cancellation summary survived while
            // both private flags and findingsIncomplete defaulted to false/None.
            {
                let mut inner = state.inner.lock().expect("state mutex poisoned");
                let record = inner
                    .delegations
                    .iter_mut()
                    .find(|record| record.id == followup_created.delegation.id)
                    .expect("followup record should exist");
                record.attempt.failed_without_output = false;
                record.attempt.original_output_unavailable = false;
                record
                    .result
                    .as_mut()
                    .expect("followup result")
                    .findings_incomplete = None;
            }
            let legacy_compact = state
                .get_delegation_result(&parent_id, &followup_created.delegation.id)
                .expect("legacy unstarted follow-up compact result should be readable");
            assert_eq!(legacy_compact.result.findings_incomplete, Some(false));
            assert_eq!(
                legacy_compact.result.original_output_unavailable,
                Some(true)
            );
            assert!(legacy_compact.result.notes.is_empty());
            let legacy_raw = state
                .get_delegation_result_output(&parent_id, &followup_created.delegation.id, 0, 4096)
                .expect("legacy unstarted follow-up output must remain summary-only");
            assert!(legacy_raw.summary_fallback);
            assert_eq!(legacy_raw.output, FOLLOWUP_CANCELED_BEFORE_START_SUMMARY);
            assert!(
                !legacy_raw
                    .output
                    .contains("Unchecked cancellation drops finding")
            );
            state
                .create_delegation_wait(
                    &parent_id,
                    CreateDelegationWaitRequest {
                        delegation_ids: vec![followup_created.delegation.id.clone()],
                        mode: DelegationWaitMode::All,
                        title: Some("Legacy unstarted followup fan-in".to_owned()),
                    },
                )
                .expect("legacy unstarted follow-up wait should fan in immediately");
            let legacy_fan_in =
                find_fan_in_prompt(&state, &parent_id, "Legacy unstarted followup fan-in");
            assert!(legacy_fan_in.contains(
                "Original child output is unavailable on the host (summary fallback only)."
            ));
            assert!(!legacy_fan_in.contains("For full output add"));
            assert!(!legacy_fan_in.contains("Findings incomplete"));
        } else {
            // Warm resident simulation of a legacy pre-upgrade direct-canceled
            // unstarted follow-up where the old path stored the generic
            // "Delegation canceled." summary, cleared queued_followup_prompt_id,
            // and left both private flags false and findingsIncomplete None.
            // Must not serve Attempt 1's High packet as summaryFallback: false;
            // reports incomplete findings + summary fallback with a separate
            // pointer to the intact child session as unconfirmed history.
            {
                let mut inner = state.inner.lock().expect("state mutex poisoned");
                let record = inner
                    .delegations
                    .iter_mut()
                    .find(|record| record.id == followup_created.delegation.id)
                    .expect("followup record should exist");
                record.attempt.failed_without_output = false;
                record.attempt.original_output_unavailable = false;
                let result = record.result.as_mut().expect("followup result");
                result.summary = "Delegation canceled.".to_owned();
                result.findings_incomplete = None;
            }
            let legacy_direct_compact = state
                .get_delegation_result(&parent_id, &followup_created.delegation.id)
                .expect("legacy direct-canceled follow-up compact result should be readable");
            assert_eq!(legacy_direct_compact.result.findings_incomplete, Some(true));
            assert_eq!(
                legacy_direct_compact.result.original_output_unavailable,
                Some(true)
            );
            assert!(
                legacy_direct_compact.result.notes.iter().any(|note| note
                    .contains("Current-attempt attribution is unconfirmed")
                    && note.contains("summaryFallback: true")
                    && note.contains(&followup_created.delegation.child_session_id)
                    && note.contains("transcript history with unconfirmed attempt attribution")),
                "legacy direct-canceled follow-up compact read must point separately to child history: {:?}",
                legacy_direct_compact.result.notes
            );
            let legacy_direct_raw = state
                .get_delegation_result_output(&parent_id, &followup_created.delegation.id, 0, 4096)
                .expect("legacy direct-canceled follow-up output must return summary fallback");
            assert!(legacy_direct_raw.summary_fallback);
            assert_eq!(legacy_direct_raw.output, "Delegation canceled.");
            assert!(
                !legacy_direct_raw
                    .output
                    .contains("Unchecked cancellation drops finding")
            );
            state
                .create_delegation_wait(
                    &parent_id,
                    CreateDelegationWaitRequest {
                        delegation_ids: vec![followup_created.delegation.id.clone()],
                        mode: DelegationWaitMode::All,
                        title: Some("Legacy direct-canceled unstarted followup fan-in".to_owned()),
                    },
                )
                .expect("legacy direct-canceled follow-up wait should fan in immediately");
            let legacy_direct_fan_in = find_fan_in_prompt(
                &state,
                &parent_id,
                "Legacy direct-canceled unstarted followup fan-in",
            );
            assert!(
                legacy_direct_fan_in.contains("Current-attempt attribution is unconfirmed")
                    && legacy_direct_fan_in.contains("summaryFallback: true")
                    && legacy_direct_fan_in.contains(&followup_created.delegation.child_session_id)
                    && legacy_direct_fan_in
                        .contains("transcript history with unconfirmed attempt attribution"),
                "legacy direct-canceled follow-up fan-in must report unconfirmed attribution and point separately to child history: {legacy_direct_fan_in}"
            );
            assert!(!legacy_direct_fan_in.contains("For full output add"));
            assert!(!legacy_direct_fan_in.contains("Findings:\n- None"));
        }
    }
    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[test]
fn fan_in_preserves_later_delegation_findings_unavailability_and_holds_within_budget() {
    let state = test_app_state();
    install_delegation_codex_runtime(&state, "fan-in-budget-parent");
    let parent_id = test_session_id(&state, Agent::Codex);

    let first = state
        .create_read_only_delegation(
            &parent_id,
            CreateDelegationRequest {
                prompt: "Review with large notes.".to_owned(),
                title: Some("Verbose reviewer".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("reviewer delegation should be created");
    let large_note = "Reviewer provenance detail ".repeat(600); // ~16 KiB each, 5 notes ~= 80 KiB > 64 KiB
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_delegation_index(&first.delegation.id)
            .expect("reviewer delegation should exist");
        let record = &mut inner.delegations[index];
        record.status = DelegationStatus::Completed;
        record.review_result_submission_attempt = 1;
        record.completed_at = Some(stamp_now());
        record.result = Some(Box::new(DelegationResult {
            base_revision: None,
            worktree_path: None,
            worker_output_unavailable: None,
            original_output_unavailable: None,
            reviewer_mcp_observations: Vec::new(),
            delegation_id: first.delegation.id.clone(),
            child_session_id: first.delegation.child_session_id.clone(),
            status: DelegationStatus::Completed,
            summary: "Reviewer completed cleanly with verbose notes.".to_owned(),
            findings: vec![DelegationFinding {
                severity: "Medium".to_owned(),
                file: Some("src/reviewer.rs".to_owned()),
                line: Some(12),
                message: "First delegation Medium finding must survive.".to_owned(),
            }],
            findings_incomplete: Some(false),
            changed_files: Vec::new(),
            observed_workspace_changes: Vec::new(),
            observed_workspace_changes_omitted: 0,
            files_inspected: Vec::new(),
            commands_run: Vec::new(),
            notes: (0..5).map(|i| format!("Note {i}: {large_note}")).collect(),
        }));
    }

    let second = state
        .create_read_only_delegation(
            &parent_id,
            CreateDelegationRequest {
                prompt: "Explore auth boundaries.".to_owned(),
                title: Some("Deleted explorer with High".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("explorer delegation should be created");
    let high_packet = "## Result\n\nStatus: completed\n\nSummary:\nFound one High issue.\n\nFindings:\n- **High · `src/auth.rs:99` — Deleted explorer High finding must survive 64 KiB fan-in.**\n\nChanged files:\n- None";
    finish_delegation_child_with_assistant_text(
        &state,
        &second.delegation.child_session_id,
        high_packet,
    );
    let _ = state
        .get_delegation_result(&parent_id, &second.delegation.id)
        .expect("explorer result should settle before child deletion");
    state
        .kill_session(&second.delegation.child_session_id)
        .expect("deleting explorer child session should succeed");

    let wait = DelegationWaitRecord {
        id: "wait-fan-in-budget".to_owned(),
        parent_session_id: parent_id.clone(),
        delegation_ids: vec![first.delegation.id.clone(), second.delegation.id.clone()],
        mode: DelegationWaitMode::All,
        created_at: stamp_now(),
        title: Some("Verbose reviewer plus deleted explorer".to_owned()),
    };
    let (prompt, attention_required) = {
        let inner = state.inner.lock().expect("state mutex poisoned");
        delegation_wait_resume_prompt_locked(&inner, &wait)
            .expect("completed delegations should produce fan-in prompt")
    };
    assert!(!attention_required);
    assert!(
        prompt.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES,
        "fan-in prompt must respect 64 KiB cap (got {} bytes)",
        prompt.len()
    );
    assert!(
        prompt.contains("First delegation Medium finding must survive."),
        "first delegation finding must survive: {prompt}"
    );
    assert!(
        prompt.contains(&second.delegation.id)
            && prompt.contains("Deleted explorer High finding must survive 64 KiB fan-in."),
        "second delegation High finding must survive verbose first delegation notes"
    );
    assert!(
        prompt.contains("Original child output is unavailable on the host")
            && prompt.contains("The original child transcript is unavailable on the host"),
        "second delegation original-unavailable disclosure must survive verbose first delegation notes"
    );
    assert!(
        prompt.contains(&format!(
            "Retrieve lists with `termal_get_session_result` using `{{\"delegationId\":\"{}\",\"submissionAttempt\":1}}` (if retention is refused, read `{{\"delegationId\":\"{}\"}}` only after confirming its `submissionAttempt` is 1). For full output, fetch that pinned compact result first, check `reviewAttemptProvenance.rawOutputAvailable`, and pass its `resultId` alongside `submissionAttempt` with `\"outputOffset\":0` and `\"outputLimit\":4096` on every page until `complete`.",
            first.delegation.id, first.delegation.id
        )),
        "budgeted Reviewer Evidence line and paging guidance must pin submissionAttempt, guard retention refusal, and require rawOutputAvailable + resultId"
    );
    assert!(
        prompt.contains(&format!(
            "- 5 note(s) omitted to fit fan-in budget; retrieve with `termal_get_session_result` using `{{\"delegationId\":\"{}\",\"submissionAttempt\":1}}` (if retention is refused, read `{{\"delegationId\":\"{}\"}}` only after confirming its `submissionAttempt` is 1).",
            first.delegation.id, first.delegation.id
        )),
        "oversized Reviewer notes should be omitted with attempt-pinned delegation retrieval pointer and retention-refusal fallback"
    );
    assert!(
        !prompt.contains(DELEGATION_WAIT_RESUME_TRUNCATED_MARKER),
        "budgeted fan-in should fit without global end-of-prompt truncation"
    );

    // Case 2: Held child alongside verbose Reviewer notes + deleted Explorer
    // must preserve the held attention block, held actions, and deleted
    // Explorer's High finding + original-unavailable disclosure within 64 KiB.
    let held_child = state
        .create_read_only_delegation(
            &parent_id,
            CreateDelegationRequest {
                prompt: "Held sibling check.".to_owned(),
                title: Some("Held sibling reviewer".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("held sibling delegation should be created");
    let held_prompt_id = "held-sibling-prompt-1".to_owned();
    let held_since = stamp_now();
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&held_child.delegation.child_session_id)
            .expect("held child session should exist");
        let child = inner
            .session_mut_by_index(child_index)
            .expect("held child should be mutable");
        child.session.status = SessionStatus::Idle;
        child.orchestrator_auto_dispatch_blocked = true;
        child.queued_prompts.push_back(QueuedPromptRecord {
            engram_ordinary_handoff: false,
            promoted_message_index: None,
            promotion_disposition_known: false,
            engram_waiting: false,
            engram_bind: None,
            engram_evaluate: None,
            engram_interrupted: false,
            source: QueuedPromptSource::User,
            attachments: Vec::new(),
            pending_prompt: PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                id: held_prompt_id.clone(),
                attachments: Vec::new(),
                timestamp: held_since.clone(),
                text: "Held prompt".to_owned(),
                expanded_text: None,
                source: None,
            },
        });
        let delegation_index = inner
            .find_delegation_index(&held_child.delegation.id)
            .expect("held delegation should exist");
        let held_record = &mut inner.delegations[delegation_index];
        held_record.status = DelegationStatus::Running;
        held_record.attempt.hold_generation = 1;
        held_record.attempt.hold = Some(DelegationHold {
            reason: DelegationHoldReason::DeliveryUnknown,
            held_since: held_since.clone(),
            last_activity_at: held_since.clone(),
            generation: 1,
            retry_eligible: false,
            next_retry_at: None,
            actions: vec![DelegationHoldAction::Cancel],
            detail: "Delivery outcome unknown after restart.".to_owned(),
            prompt_id: held_prompt_id.clone(),
            attempts: 1,
        });
    }
    let wait_with_hold = DelegationWaitRecord {
        id: "wait-fan-in-budget-hold".to_owned(),
        parent_session_id: parent_id.clone(),
        delegation_ids: vec![
            first.delegation.id.clone(),
            second.delegation.id.clone(),
            held_child.delegation.id.clone(),
        ],
        mode: DelegationWaitMode::All,
        created_at: stamp_now(),
        title: Some("Verbose reviewer, deleted explorer, and held sibling".to_owned()),
    };
    let (prompt_with_hold, attention_with_hold) = {
        let inner = state.inner.lock().expect("state mutex poisoned");
        delegation_wait_resume_prompt_locked(&inner, &wait_with_hold)
            .expect("terminal plus held delegations should produce fan-in prompt")
    };
    assert!(attention_with_hold);
    assert!(prompt_with_hold.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES);
    assert!(prompt_with_hold.contains("Deleted explorer High finding must survive 64 KiB fan-in."));
    assert!(prompt_with_hold.contains("Original child output is unavailable on the host"));
    assert!(
        prompt_with_hold.contains("Needs attention (held, not completed; this wait has ended):")
            && prompt_with_hold.contains(&held_child.delegation.id)
            && prompt_with_hold.contains("Hold generation: 1")
            && prompt_with_hold.contains("Delivery outcome unknown after restart."),
        "held child attention section must survive verbose preceding results"
    );

    // Case 3: Multiple valid producer-contract Reviewer results (each with a
    // <= 16 KiB summary and 80 <= 100 findings, collectively exceeding 64 KiB
    // even after per-line capping) must condense oversized Reviewer findings to
    // exact severity counts with attempt-pinned retrieval pointers while
    // keeping the deleted Explorer's High finding, unavailability disclosure,
    // and held sibling intact within 64 KiB.
    let mut multi_reviewers = vec![first.delegation.id.clone()];
    for reviewer_index in 1..4 {
        let extra = state
            .create_read_only_delegation(
                &parent_id,
                CreateDelegationRequest {
                    prompt: format!("Valid reviewer #{reviewer_index}."),
                    title: Some(format!("Valid verbose reviewer #{reviewer_index}")),
                    cwd: None,
                    agent: Some(Agent::Codex),
                    model: None,
                    mode: Some(DelegationMode::Reviewer),
                    write_policy: Some(DelegationWritePolicy::ReadOnly),
                },
            )
            .expect("extra reviewer delegation should be created");
        multi_reviewers.push(extra.delegation.id);
    }
    let valid_large_summary = "Valid 12 KiB reviewer summary block. ".repeat(320); // ~11.8 KiB <= 16 KiB
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        for (reviewer_slot, reviewer_id) in multi_reviewers.iter().enumerate() {
            let index = inner
                .find_delegation_index(reviewer_id)
                .expect("reviewer delegation should exist");
            let child_session_id = inner.delegations[index].child_session_id.clone();
            let record = &mut inner.delegations[index];
            record.status = DelegationStatus::Completed;
            record.review_result_submission_attempt = (reviewer_slot as u32) + 1;
            record.completed_at = Some(stamp_now());
            record.result = Some(Box::new(DelegationResult {
                base_revision: None,
                worktree_path: None,
                worker_output_unavailable: None,
                original_output_unavailable: None,
                reviewer_mcp_observations: Vec::new(),
                delegation_id: reviewer_id.clone(),
                child_session_id,
                status: DelegationStatus::Completed,
                summary: valid_large_summary.clone(),
                findings: (0..80)
                    .map(|i| DelegationFinding {
                        severity: if i < 2 {
                            "High".to_owned()
                        } else {
                            "Medium".to_owned()
                        },
                        file: Some(format!("src/r{reviewer_slot}_mod_{i}.rs")),
                        line: Some(i + 1),
                        message: format!(
                            "Valid reviewer #{reviewer_slot} finding #{i} {}",
                            "x".repeat(260)
                        ),
                    })
                    .collect(),
                findings_incomplete: Some(false),
                changed_files: Vec::new(),
                observed_workspace_changes: Vec::new(),
                observed_workspace_changes_omitted: 0,
                files_inspected: Vec::new(),
                commands_run: Vec::new(),
                notes: Vec::new(),
            }));
        }
    }
    let mut multi_ids = multi_reviewers.clone();
    multi_ids.push(second.delegation.id.clone());
    multi_ids.push(held_child.delegation.id.clone());
    let wait_multi_valid = DelegationWaitRecord {
        id: "wait-fan-in-budget-multi-valid".to_owned(),
        parent_session_id: parent_id.clone(),
        delegation_ids: multi_ids,
        mode: DelegationWaitMode::All,
        created_at: stamp_now(),
        title: Some("Four valid large reviewers, deleted explorer, and held sibling".to_owned()),
    };
    let (condensed_prompt, condensed_attention) = {
        let inner = state.inner.lock().expect("state mutex poisoned");
        delegation_wait_resume_prompt_locked(&inner, &wait_multi_valid)
            .expect("multi-reviewer fan-in should render within 64 KiB")
    };
    assert!(condensed_attention);
    assert!(condensed_prompt.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES);
    assert!(
        condensed_prompt
            .contains("Findings condensed to fit fan-in budget (2 High, 78 Medium; total 80)"),
        "oversized valid Reviewer findings must condense to exact severity counts instead of dropping findings: {condensed_prompt}"
    );
    assert!(
        multi_reviewers.iter().enumerate().any(|(slot, id)| {
            let attempt = slot + 1;
            condensed_prompt.contains(&format!(
                "Retrieve the full findings list with `termal_get_session_result` using `{{\"delegationId\":\"{id}\",\"submissionAttempt\":{attempt}}}` (if retention is refused, read `{{\"delegationId\":\"{id}\"}}` only after confirming its `submissionAttempt` is {attempt})."
            ))
        }),
        "condensed Reviewer findings must pin submissionAttempt with retention-refusal fallback in the retrieval pointer"
    );
    assert!(
        condensed_prompt.contains("Deleted explorer High finding must survive 64 KiB fan-in.")
            && condensed_prompt.contains("Original child output is unavailable on the host")
            && condensed_prompt.contains(&held_child.delegation.id)
            && condensed_prompt
                .contains("Needs attention (held, not completed; this wait has ended):"),
        "deleted Explorer High finding, unavailability disclosure, and held child must survive four valid oversized Reviewers"
    );

    // Defense-in-depth marker check: even when raw global truncation runs, it
    // must direct readers to compact retained results first and never promise
    // outputOffset paging unconditionally for unavailable originals.
    let raw_truncated = limit_delegation_wait_resume_prompt(
        "z".repeat(MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES + 128),
    );
    assert!(raw_truncated.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES);
    assert!(raw_truncated.ends_with(DELEGATION_WAIT_RESUME_TRUNCATED_MARKER));
    assert!(
        DELEGATION_WAIT_RESUME_TRUNCATED_MARKER
            .contains("only when that result reports the original output is available")
    );
    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[test]
fn unstructured_reviewer_cancel_and_failure_preserve_incompleteness_and_unavailability() {
    let find_fan_in_prompt = |state: &AppState, parent_id: &str, title: &str| -> String {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let parent = inner
            .sessions
            .iter()
            .find(|record| record.session.id == parent_id)
            .expect("parent session should exist");
        parent
            .session
            .messages
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::Text {
                    author: Author::You,
                    text,
                    ..
                } if text.contains(title) => Some(text.clone()),
                _ => None,
            })
            .or_else(|| {
                parent
                    .queued_prompts
                    .iter()
                    .rev()
                    .map(|queued| queued.pending_prompt.text.clone())
                    .find(|text| text.contains(title))
            })
            .unwrap_or_else(|| panic!("parent should receive fan-in prompt `{title}`"))
    };

    // Case 1: Stop-conflict cancellation after a Reviewer emitted a High
    // finding packet before structured submission must mark findings incomplete
    // (never Findings: None) while paged output remains retrievable, and must
    // disclose originalOutputUnavailable after child deletion.
    let state = test_app_state();
    install_delegation_codex_runtime(&state, "cancel-stop-conflict-reviewer");
    let parent_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_id,
            CreateDelegationRequest {
                prompt: "Review cancellation findings.".to_owned(),
                title: Some("Stop-conflict canceled reviewer".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("reviewer delegation should be created");
    state
        .create_delegation_wait(
            &parent_id,
            CreateDelegationWaitRequest {
                delegation_ids: vec![created.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Canceled reviewer fan-in".to_owned()),
            },
        )
        .expect("wait should be scheduled");

    let high_packet = "## Result\n\nStatus: completed\n\nSummary:\nFound one High issue before structured submission.\n\nFindings:\n- **High · `src/lib.rs:77` — Canceled reviewer prose finding must not become None.**\n\nChanged files:\n- None";
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&created.delegation.child_session_id)
            .expect("child session should exist");
        let msg_id = inner.next_message_id();
        let child = inner
            .session_mut_by_index(child_index)
            .expect("child session should be mutable");
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: msg_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: high_packet.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        child.session.status = SessionStatus::Stopping;
        child.runtime_stop_in_progress = true;
    }

    let canceled = state
        .cancel_delegation(&parent_id, &created.delegation.id)
        .expect("cancel_delegation should settle on stop conflict");
    assert_eq!(canceled.delegation.status, DelegationStatus::Canceled);
    let cancel_result = canceled
        .delegation
        .result
        .as_ref()
        .expect("canceled reviewer should include compact result");
    assert_eq!(cancel_result.status, DelegationStatus::Canceled);
    assert_eq!(cancel_result.findings_incomplete, Some(true));
    assert_eq!(cancel_result.original_output_unavailable, None);

    let compact = state
        .get_delegation_result(&parent_id, &created.delegation.id)
        .expect("compact result should be readable");
    assert_eq!(compact.result.status, DelegationStatus::Canceled);
    assert_eq!(compact.result.findings_incomplete, Some(true));
    assert_eq!(compact.result.original_output_unavailable, None);

    let raw = state
        .get_delegation_result_output(&parent_id, &created.delegation.id, 0, 4096)
        .expect("paged original output should remain readable");
    assert!(!raw.summary_fallback);
    assert!(raw.complete);
    assert_eq!(raw.output, high_packet);

    let fan_in_prompt = find_fan_in_prompt(&state, &parent_id, "Canceled reviewer fan-in");
    assert!(
        fan_in_prompt
            .contains("- Findings incomplete. Read the original with `termal_get_session_result`"),
        "canceled reviewer fan-in must direct reader to retrievable original output: {fan_in_prompt}"
    );
    assert!(
        !fan_in_prompt.contains("Findings:\n- None"),
        "canceled reviewer fan-in must never report Findings: None while original has findings: {fan_in_prompt}"
    );

    // Deleting the canceled Reviewer child later must project
    // originalOutputUnavailable: true and replace the live paging locator.
    state
        .kill_session(&created.delegation.child_session_id)
        .expect("child deletion should succeed");
    let after_delete = state
        .get_delegation_result(&parent_id, &created.delegation.id)
        .expect("compact result should remain readable after child deletion");
    assert_eq!(after_delete.result.findings_incomplete, Some(true));
    assert_eq!(after_delete.result.original_output_unavailable, Some(true));
    state
        .create_delegation_wait(
            &parent_id,
            CreateDelegationWaitRequest {
                delegation_ids: vec![created.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Canceled deleted reviewer fan-in".to_owned()),
            },
        )
        .expect("post-delete wait should fire immediately");
    let deleted_fan_in = find_fan_in_prompt(&state, &parent_id, "Canceled deleted reviewer fan-in");
    assert!(
        deleted_fan_in.contains("Original child output is unavailable on the host")
            && deleted_fan_in.contains("The original child transcript is unavailable on the host")
            && deleted_fan_in.contains("Findings incomplete."),
        "deleted canceled reviewer fan-in must disclose unavailable original: {deleted_fan_in}"
    );
    assert!(!deleted_fan_in.contains("Read the original with `termal_get_session_result`"));
    assert!(!deleted_fan_in.contains("Findings:\n- None"));

    // Case 2: Normal stop appends a stop marker after a Reviewer emitted a
    // High finding before structured submission -> StopMarkerMasked guidance.
    let masked_state = test_app_state();
    install_delegation_codex_runtime(&masked_state, "cancel-normal-reviewer");
    let masked_parent = test_session_id(&masked_state, Agent::Codex);
    let masked = masked_state
        .create_read_only_delegation(
            &masked_parent,
            CreateDelegationRequest {
                prompt: "Review normal cancellation.".to_owned(),
                title: Some("Normal canceled reviewer".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("normal reviewer delegation should be created");
    masked_state
        .create_delegation_wait(
            &masked_parent,
            CreateDelegationWaitRequest {
                delegation_ids: vec![masked.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Normal canceled reviewer fan-in".to_owned()),
            },
        )
        .expect("wait should be scheduled");
    {
        let mut inner = masked_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&masked.delegation.child_session_id)
            .expect("child session should exist");
        let msg_id = inner.next_message_id();
        let child = inner
            .session_mut_by_index(child_index)
            .expect("child session should be mutable");
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: msg_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: high_packet.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        let stop_id = inner.next_message_id();
        let child = inner
            .session_mut_by_index(child_index)
            .expect("child session should be mutable");
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: stop_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: "Turn stopped by user.".to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        child.session.status = SessionStatus::Stopping;
        child.runtime_stop_in_progress = true;
    }
    let masked_canceled = masked_state
        .cancel_delegation(&masked_parent, &masked.delegation.id)
        .expect("normal cancel should settle");
    assert_eq!(
        masked_canceled.delegation.status,
        DelegationStatus::Canceled
    );
    assert_eq!(
        masked_canceled
            .delegation
            .result
            .as_ref()
            .and_then(|result| result.findings_incomplete),
        Some(true)
    );
    let masked_fan_in = find_fan_in_prompt(
        &masked_state,
        &masked_parent,
        "Normal canceled reviewer fan-in",
    );
    assert!(
        masked_fan_in.contains("Findings incomplete.")
            && masked_fan_in
                .contains("Pre-stop assistant output may exist before the host stop marker")
            && masked_fan_in.contains(&masked.delegation.child_session_id),
        "stop-marker masked canceled reviewer must direct inspection to child session: {masked_fan_in}"
    );
    assert!(!masked_fan_in.contains("Findings:\n- None"));

    // Case 3: Removing a running Reviewer child after it emitted partial prose
    // before structured submission must mark findings_incomplete + unavailable.
    let removed_state = test_app_state();
    let removed_parent = test_session_id(&removed_state, Agent::Codex);
    let removed = removed_state
        .create_read_only_delegation(
            &removed_parent,
            CreateDelegationRequest {
                prompt: "Review before child removal.".to_owned(),
                title: Some("Removed running reviewer".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("reviewer delegation should be created");
    removed_state
        .create_delegation_wait(
            &removed_parent,
            CreateDelegationWaitRequest {
                delegation_ids: vec![removed.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Removed reviewer fan-in".to_owned()),
            },
        )
        .expect("wait should be scheduled");
    {
        let mut inner = removed_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&removed.delegation.child_session_id)
            .expect("child session should exist");
        let msg_id = inner.next_message_id();
        push_message_on_record(
            &mut inner.sessions[child_index],
            Message::Text {
                attachments: Vec::new(),
                id: msg_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: "Partial High finding before reviewer child session removal.".to_owned(),
                expanded_text: None,
                source: None,
            },
        );
    }
    removed_state
        .kill_session(&removed.delegation.child_session_id)
        .expect("removing reviewer child should succeed");
    let removed_compact = removed_state
        .get_delegation_result(&removed_parent, &removed.delegation.id)
        .expect("compact result should be readable");
    assert_eq!(removed_compact.result.status, DelegationStatus::Failed);
    assert_eq!(removed_compact.result.findings_incomplete, Some(true));
    assert_eq!(
        removed_compact.result.original_output_unavailable,
        Some(true)
    );
    let removed_fan_in =
        find_fan_in_prompt(&removed_state, &removed_parent, "Removed reviewer fan-in");
    assert!(removed_fan_in.contains("Findings incomplete."));
    assert!(removed_fan_in.contains("Original child output is unavailable on the host"));
    assert!(!removed_fan_in.contains("Findings:\n- None"));

    // Case 4 (M1): Canceling a Reviewer that already submitted a provisional
    // structured review (with findings, without prose) after a normal stop
    // marker must mark findings_incomplete == Some(true),
    // originalOutputUnavailable == Some(true), AND return summaryFallback: true
    // on paged output instead of paging the stop marker.
    let (prov_state, _sender, prov_parent) = mailbox_test_state();
    let (prov_id, prov_child) = install_required_review_delegation(&prov_state, &prov_parent);
    let mut prov_req = structured_review_request();
    prov_req.findings = vec![SubmitDelegationReviewFinding {
        severity: "High".to_owned(),
        file: Some("src/auth.rs".to_owned()),
        line: Some(18),
        message: "Provisional High finding before cancel.".to_owned(),
    }];
    prov_state
        .submit_delegation_review_result(&prov_child, prov_req)
        .expect("provisional structured submission should succeed");
    {
        let mut inner = prov_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&prov_child)
            .expect("provisional child should exist");
        let stop_id = inner.next_message_id();
        push_message_on_record(
            &mut inner.sessions[child_index],
            Message::Text {
                attachments: Vec::new(),
                id: stop_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: "Turn stopped by user.".to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        let index = inner
            .find_delegation_index(&prov_id)
            .expect("delegation should exist");
        mark_delegation_canceled_locked(
            &mut inner,
            index,
            Some("Canceled before settle.".to_owned()),
        );
    }
    let prov_compact = prov_state
        .get_delegation_result(&prov_parent, &prov_id)
        .expect("canceled provisional reviewer compact result should be readable");
    assert_eq!(prov_compact.result.status, DelegationStatus::Canceled);
    assert_eq!(prov_compact.result.findings_incomplete, Some(true));
    assert_eq!(prov_compact.result.original_output_unavailable, Some(true));
    let prov_paged = prov_state
        .get_delegation_result_output(&prov_parent, &prov_id, 0, 4096)
        .expect("paged output should return summary fallback");
    assert!(
        prov_paged.summary_fallback,
        "normal cancel after provisional submission with no prose must return summaryFallback: true"
    );
    assert_eq!(prov_paged.output, prov_compact.result.summary);

    // Case 5: Quiet Reviewer canceled before emitting any prose or provisional
    // submission cleanly reports findings_incomplete == Some(false) and None.
    let quiet_state = test_app_state();
    install_delegation_codex_runtime(&quiet_state, "cancel-quiet-reviewer");
    let quiet_parent = test_session_id(&quiet_state, Agent::Codex);
    let quiet = quiet_state
        .create_read_only_delegation(
            &quiet_parent,
            CreateDelegationRequest {
                prompt: "Quiet reviewer cancel control.".to_owned(),
                title: Some("Quiet canceled reviewer".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("quiet reviewer delegation should be created");
    quiet_state
        .create_delegation_wait(
            &quiet_parent,
            CreateDelegationWaitRequest {
                delegation_ids: vec![quiet.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Quiet canceled reviewer fan-in".to_owned()),
            },
        )
        .expect("quiet wait should be scheduled");
    {
        let mut inner = quiet_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&quiet.delegation.child_session_id)
            .expect("quiet child session should exist");
        let child = inner
            .session_mut_by_index(child_index)
            .expect("quiet child should be mutable");
        child.session.status = SessionStatus::Stopping;
        child.runtime_stop_in_progress = true;
    }
    let quiet_canceled = quiet_state
        .cancel_delegation(&quiet_parent, &quiet.delegation.id)
        .expect("quiet cancel should settle");
    assert_eq!(quiet_canceled.delegation.status, DelegationStatus::Canceled);
    assert_eq!(
        quiet_canceled
            .delegation
            .result
            .as_ref()
            .and_then(|result| result.findings_incomplete),
        Some(false)
    );
    let quiet_fan_in = find_fan_in_prompt(
        &quiet_state,
        &quiet_parent,
        "Quiet canceled reviewer fan-in",
    );
    assert!(quiet_fan_in.contains("Findings:\n- None"));
    assert!(!quiet_fan_in.contains("Findings incomplete"));

    // Case 6a (M2): Durable mailbox submission committed while the child is still
    // Active (paused before record_delegation_review_submission) must not allow
    // cancel_delegation to certify zero findings; and a late record call on that
    // canceled record must keep it fail-closed while still returning conflict.
    let (race_state, _race_sender, race_parent) = mailbox_test_state();
    let (race_id, race_child) = install_required_review_delegation(&race_state, &race_parent);
    race_state
        .create_delegation_wait(
            &race_parent,
            CreateDelegationWaitRequest {
                delegation_ids: vec![race_id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Raced durable submission cancel fan-in".to_owned()),
            },
        )
        .expect("race wait should be scheduled");
    let mut race_req = structured_review_request();
    race_req.findings = vec![SubmitDelegationReviewFinding {
        severity: "High".to_owned(),
        file: Some("src/race.rs".to_owned()),
        line: Some(42),
        message: "Durable High finding racing cancellation.".to_owned(),
    }];
    let validated_race = race_state
        .validate_delegation_review_submission(&race_child, race_req)
        .expect("race submission should validate");
    let race_body = serde_json::to_string(&validated_race.envelope).expect("envelope JSON");
    race_state
        .mailbox_store
        .append_delegation_review_result(&MailboxAppendInput {
            sender_session_id: validated_race.child_session_id.clone(),
            sender_name: validated_race.sender_name.clone(),
            target_session_id: validated_race.parent_session_id.clone(),
            target_name: validated_race.target_name.clone(),
            topic: Some(DELEGATION_REVIEW_RESULT_TOPIC.to_owned()),
            state_stamp: Some(format!(
                "{}:{}",
                validated_race.delegation_id, validated_race.submission_attempt
            )),
            body: race_body,
            idempotency_key: delegation_review_result_idempotency_key(
                &validated_race.delegation_id,
                validated_race.submission_attempt,
            ),
        })
        .expect("durable mailbox append should succeed before record step");
    // Child has an active runtime (turn in progress) when cancel_delegation runs
    // between mailbox append and record_delegation_review_submission.
    let (race_runtime, _race_rx) = test_claude_runtime_handle("race-reviewer");
    {
        let mut inner = race_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&race_child)
            .expect("race child should exist");
        let child = inner
            .session_mut_by_index(child_index)
            .expect("race child should be mutable");
        child.runtime = SessionRuntime::Claude(race_runtime);
        child.session.status = SessionStatus::Active;
    }
    let race_canceled = race_state
        .cancel_delegation(&race_parent, &race_id)
        .expect("cancel during durable submission window should settle");
    assert_eq!(race_canceled.delegation.status, DelegationStatus::Canceled);
    let race_result = race_canceled
        .delegation
        .result
        .as_ref()
        .expect("canceled raced delegation should include compact result");
    assert_eq!(race_result.findings_incomplete, Some(true));
    assert_eq!(race_result.original_output_unavailable, Some(true));
    let race_fan_in = find_fan_in_prompt(
        &race_state,
        &race_parent,
        "Raced durable submission cancel fan-in",
    );
    assert!(race_fan_in.contains("Findings incomplete."));
    assert!(!race_fan_in.contains("Findings:\n- None"));
    let late_err = race_state
        .record_delegation_review_submission(&validated_race)
        .expect_err("late record on canceled delegation must still return conflict");
    assert_eq!(late_err.status, StatusCode::CONFLICT);
    let race_compact_after_late = race_state
        .get_delegation_result(&race_parent, &race_id)
        .expect("compact result should remain readable after late record");
    assert_eq!(
        race_compact_after_late.result.findings_incomplete,
        Some(true)
    );
    assert_eq!(
        race_compact_after_late.result.original_output_unavailable,
        Some(true)
    );

    // Case 6b (M1/M2): Validated submission paused BEFORE mailbox append while
    // cancel_delegation runs (mailbox read returns Ok(None), but the in-flight
    // submission guard is live). Cancellation AND its queued fan-in must
    // immediately fail closed instead of certifying zero findings, and the
    // subsequent append + record call still returns CONFLICT while keeping
    // fail-closed provenance.
    let (late_state, _late_sender, late_parent) = mailbox_test_state();
    let (late_id, late_child) = install_required_review_delegation(&late_state, &late_parent);
    late_state
        .create_delegation_wait(
            &late_parent,
            CreateDelegationWaitRequest {
                delegation_ids: vec![late_id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("In-flight pre-append cancel fan-in".to_owned()),
            },
        )
        .expect("late wait should be scheduled");
    let (late_runtime, _late_rx) = test_claude_runtime_handle("late-race-reviewer");
    {
        let mut inner = late_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&late_child)
            .expect("late child should exist");
        let child = inner
            .session_mut_by_index(child_index)
            .expect("late child should be mutable");
        child.runtime = SessionRuntime::Claude(late_runtime);
        child.session.status = SessionStatus::Active;
    }
    let mut late_req = structured_review_request();
    late_req.findings = vec![SubmitDelegationReviewFinding {
        severity: "High".to_owned(),
        file: Some("src/late_race.rs".to_owned()),
        line: Some(7),
        message: "In-flight High finding paused before mailbox append.".to_owned(),
    }];
    let validated_late = late_state
        .validate_delegation_review_submission(&late_child, late_req)
        .expect("late submission should validate before cancel");
    let late_canceled = late_state
        .cancel_delegation(&late_parent, &late_id)
        .expect("cancel while validated submission is in flight must settle");
    assert_eq!(late_canceled.delegation.status, DelegationStatus::Canceled);
    let late_cancel_result = late_canceled
        .delegation
        .result
        .as_ref()
        .expect("canceled delegation with in-flight submission should have compact result");
    assert_eq!(late_cancel_result.findings_incomplete, Some(true));
    assert_eq!(late_cancel_result.original_output_unavailable, Some(true));
    let late_fan_in = find_fan_in_prompt(
        &late_state,
        &late_parent,
        "In-flight pre-append cancel fan-in",
    );
    assert!(late_fan_in.contains("Findings incomplete."));
    assert!(!late_fan_in.contains("Findings:\n- None"));
    let late_persist_err = late_state
        .persist_validated_delegation_review_submission(&validated_late)
        .expect_err("persisting paused submission after cancel must still return conflict");
    assert_eq!(late_persist_err.status, StatusCode::CONFLICT);
    drop(validated_late);
    assert!(
        late_state
            .inner
            .lock()
            .expect("state mutex poisoned")
            .in_flight_delegation_review_submissions
            .is_empty(),
        "dropping validated submission must clear in-flight tracking"
    );
    let late_compact = late_state
        .get_delegation_result(&late_parent, &late_id)
        .expect("compact result should remain readable after late persist conflict");
    assert_eq!(late_compact.result.findings_incomplete, Some(true));
    assert_eq!(late_compact.result.original_output_unavailable, Some(true));

    // Case 7 (M3): Legacy pre-Wave-11 canceled Reviewer (findings_incomplete: None,
    // failed_without_output: false) queried via BOTH default and attempt-selected
    // reads must mark findings_incomplete == Some(true), report
    // originalOutputUnavailable == Some(true) + rawOutputAvailable == false, and
    // refuse to page unattributed High prose via get_delegation_result_output_selected.
    let (legacy_state, _legacy_sender, legacy_parent) = mailbox_test_state();
    let (legacy_id, legacy_child) =
        install_required_review_delegation(&legacy_state, &legacy_parent);
    {
        let mut inner = legacy_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&legacy_child)
            .expect("legacy child should exist");
        let msg_id = inner.next_message_id();
        push_message_on_record(
            &mut inner.sessions[child_index],
            Message::Text {
                attachments: Vec::new(),
                id: msg_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: high_packet.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        let index = inner
            .find_delegation_index(&legacy_id)
            .expect("legacy delegation should exist");
        let record = &mut inner.delegations[index];
        record.status = DelegationStatus::Canceled;
        record.completed_at = Some(stamp_now());
        record.review_result_schema_version = None;
        record.attempt.failed_without_output = false;
        record.attempt.original_output_unavailable = false;
        record.result = Some(Box::new(DelegationResult {
            base_revision: None,
            worktree_path: None,
            worker_output_unavailable: None,
            original_output_unavailable: None,
            reviewer_mcp_observations: Vec::new(),
            delegation_id: legacy_id.clone(),
            child_session_id: legacy_child.clone(),
            status: DelegationStatus::Canceled,
            summary: "Delegation canceled.".to_owned(),
            findings: Vec::new(),
            findings_incomplete: None,
            changed_files: Vec::new(),
            observed_workspace_changes: Vec::new(),
            observed_workspace_changes_omitted: 0,
            files_inspected: Vec::new(),
            commands_run: Vec::new(),
            notes: Vec::new(),
        }));
    }
    let legacy_default = legacy_state
        .get_delegation_result(&legacy_parent, &legacy_id)
        .expect("default read on legacy canceled reviewer should succeed");
    assert_eq!(legacy_default.result.findings_incomplete, Some(true));
    assert_eq!(
        legacy_default.result.original_output_unavailable,
        Some(true)
    );
    let legacy_selected = legacy_state
        .get_delegation_result_selected(
            &legacy_parent,
            &legacy_id,
            &DelegationResultSelection {
                submission_attempt: Some(1),
                result_id: None,
            },
        )
        .expect("attempt-selected read on legacy canceled reviewer should succeed");
    assert_eq!(legacy_selected.result.findings_incomplete, Some(true));
    assert_eq!(
        legacy_selected.result.original_output_unavailable,
        Some(true)
    );
    assert!(
        !legacy_selected
            .review_attempt_provenance
            .as_ref()
            .expect("retained provenance")
            .raw_output_available,
        "attempt-selected read on legacy canceled reviewer must withhold unattributed raw output"
    );
    let legacy_selected_output_err = legacy_state
        .get_delegation_result_output_selected(
            &legacy_parent,
            &legacy_id,
            0,
            4096,
            &DelegationResultSelection {
                submission_attempt: Some(1),
                result_id: legacy_selected.result_id.clone(),
            },
        )
        .expect_err("attempt-selected paging must refuse unattributed legacy canceled prose");
    assert_eq!(legacy_selected_output_err.status, StatusCode::NOT_FOUND);

    // Case 8 (M4): Budgeted (>64 KiB) fan-in containing an unstructured failed
    // Reviewer must keep submissionAttempt pinning with retention-refusal
    // fallback and resultId paging guidance so a subsequent follow-up cannot
    // hijack recovery links.
    let budget_state = test_app_state();
    install_delegation_codex_runtime(&budget_state, "budget-unstructured-reviewer");
    let budget_parent = test_session_id(&budget_state, Agent::Codex);
    let verbose_sibling = budget_state
        .create_read_only_delegation(
            &budget_parent,
            CreateDelegationRequest {
                prompt: "Verbose sibling reviewer.".to_owned(),
                title: Some("Verbose sibling reviewer".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("verbose sibling should be created");
    let unstructured_failed = budget_state
        .create_read_only_delegation(
            &budget_parent,
            CreateDelegationRequest {
                prompt: "Failed unstructured reviewer.".to_owned(),
                title: Some("Failed unstructured reviewer".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("unstructured failed reviewer should be created");
    let large_note = "Verbose sibling detail ".repeat(700);
    {
        let mut inner = budget_state.inner.lock().expect("state mutex poisoned");
        let sibling_index = inner
            .find_delegation_index(&verbose_sibling.delegation.id)
            .expect("sibling should exist");
        let sibling_record = &mut inner.delegations[sibling_index];
        sibling_record.status = DelegationStatus::Completed;
        sibling_record.review_result_submission_attempt = 1;
        sibling_record.completed_at = Some(stamp_now());
        sibling_record.result = Some(Box::new(DelegationResult {
            base_revision: None,
            worktree_path: None,
            worker_output_unavailable: None,
            original_output_unavailable: None,
            reviewer_mcp_observations: Vec::new(),
            delegation_id: verbose_sibling.delegation.id.clone(),
            child_session_id: verbose_sibling.delegation.child_session_id.clone(),
            status: DelegationStatus::Completed,
            summary: "Verbose sibling completed cleanly.".to_owned(),
            findings: Vec::new(),
            findings_incomplete: Some(false),
            changed_files: Vec::new(),
            observed_workspace_changes: Vec::new(),
            observed_workspace_changes_omitted: 0,
            files_inspected: Vec::new(),
            commands_run: Vec::new(),
            notes: (0..5).map(|i| format!("Note {i}: {large_note}")).collect(),
        }));
        let failed_child_index = inner
            .find_session_index(&unstructured_failed.delegation.child_session_id)
            .expect("failed child should exist");
        let msg_id = inner.next_message_id();
        push_message_on_record(
            &mut inner.sessions[failed_child_index],
            Message::Text {
                attachments: Vec::new(),
                id: msg_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: high_packet.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        let failed_index = inner
            .find_delegation_index(&unstructured_failed.delegation.id)
            .expect("failed reviewer should exist");
        mark_delegation_failed_locked(&mut inner, failed_index, "Reviewer runtime errored.");
    }
    let budget_wait = DelegationWaitRecord {
        id: "wait-budget-unstructured-reviewer".to_owned(),
        parent_session_id: budget_parent.clone(),
        delegation_ids: vec![
            verbose_sibling.delegation.id.clone(),
            unstructured_failed.delegation.id.clone(),
        ],
        mode: DelegationWaitMode::All,
        created_at: stamp_now(),
        title: Some("Budgeted unstructured failed reviewer".to_owned()),
    };
    let (budget_prompt, _) = {
        let inner = budget_state.inner.lock().expect("state mutex poisoned");
        delegation_wait_resume_prompt_locked(&inner, &budget_wait)
            .expect("budgeted fan-in should render")
    };
    assert!(budget_prompt.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES);
    assert!(
        budget_prompt.contains(&format!(
            "Retrieve lists with `termal_get_session_result` using `{{\"delegationId\":\"{}\",\"submissionAttempt\":1}}` (if retention is refused, read `{{\"delegationId\":\"{}\"}}` only after confirming its `submissionAttempt` is 1).",
            unstructured_failed.delegation.id, unstructured_failed.delegation.id
        )),
        "budgeted unstructured failed Reviewer Evidence line must pin submissionAttempt: {budget_prompt}"
    );
    assert!(
        budget_prompt.contains(&format!(
            "- Findings incomplete. Read the original with `termal_get_session_result` by fetching `{{\"delegationId\":\"{}\",\"submissionAttempt\":1}}` first",
            unstructured_failed.delegation.id
        )),
        "unstructured failed Reviewer Findings incomplete guidance must pin submissionAttempt: {budget_prompt}"
    );

    // Unbudgeted (<64 KiB) fan-in for the same unstructured failed Reviewer must
    // also pin submissionAttempt in BOTH its Evidence line and Findings
    // incomplete guidance so a later follow-up cannot hijack attempt 1 recovery.
    let unbudgeted_wait = DelegationWaitRecord {
        id: "wait-unbudgeted-unstructured-reviewer".to_owned(),
        parent_session_id: budget_parent.clone(),
        delegation_ids: vec![unstructured_failed.delegation.id.clone()],
        mode: DelegationWaitMode::All,
        created_at: stamp_now(),
        title: Some("Unbudgeted unstructured failed reviewer".to_owned()),
    };
    let (unbudgeted_prompt, _) = {
        let inner = budget_state.inner.lock().expect("state mutex poisoned");
        delegation_wait_resume_prompt_locked(&inner, &unbudgeted_wait)
            .expect("unbudgeted fan-in should render")
    };
    assert!(unbudgeted_prompt.len() < MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES);
    assert!(
        unbudgeted_prompt.contains(&format!(
            "Retrieve lists with `termal_get_session_result` using `{{\"delegationId\":\"{}\",\"submissionAttempt\":1}}` (if retention is refused, read `{{\"delegationId\":\"{}\"}}` only after confirming its `submissionAttempt` is 1).",
            unstructured_failed.delegation.id, unstructured_failed.delegation.id
        )),
        "unbudgeted unstructured failed Reviewer Evidence line must pin submissionAttempt: {unbudgeted_prompt}"
    );
    assert!(
        unbudgeted_prompt.contains("pass its `resultId` alongside `submissionAttempt`"),
        "unbudgeted unstructured failed Reviewer paging guidance must require pinned resultId: {unbudgeted_prompt}"
    );
    assert!(
        !unbudgeted_prompt.contains(&format!(
            "Retrieve lists with `termal_get_session_result` using `{{\"delegationId\":\"{}\"}}`.",
            unstructured_failed.delegation.id
        )),
        "unbudgeted unstructured failed Reviewer must not emit unpinned delegationId-only Evidence guidance: {unbudgeted_prompt}"
    );

    // Case 9 (R2 M2): Follow-up admission on a failed unstructured Reviewer with
    // no assistant output (where persisted result.original_output_unavailable is
    // None while retained capture projects Some(true)) must pass the reservation
    // semantic-cut gate and rearm cleanly to attempt 2.
    let (followup_state, _followup_sender, followup_parent) = mailbox_test_state();
    let (followup_id, _followup_child) =
        install_required_review_delegation(&followup_state, &followup_parent);
    {
        let mut inner = followup_state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_delegation_index(&followup_id)
            .expect("followup reviewer should exist");
        mark_delegation_failed_locked(&mut inner, index, "Reviewer exited before writing output.");
        assert_eq!(
            inner.delegations[index]
                .result
                .as_ref()
                .expect("failed reviewer should store result")
                .original_output_unavailable,
            None,
            "persisted raw result starts with original_output_unavailable == None"
        );
    }
    let projected_before_followup = followup_state
        .get_delegation_result(&followup_parent, &followup_id)
        .expect("failed reviewer result should be readable");
    assert_eq!(
        projected_before_followup.result.original_output_unavailable,
        Some(true)
    );
    install_delegation_codex_runtime(&followup_state, "projected-failed-reviewer-followup");
    let rearmed = followup_state
        .followup_delegation(
            &followup_parent,
            &followup_id,
            "Retry review after fixing transient exit.".to_owned(),
        )
        .expect("follow-up on projected failed Reviewer must not conflict at reservation gate");
    assert_eq!(rearmed.delegation.status, DelegationStatus::Running);
    assert_eq!(rearmed.delegation.review_result_submission_attempt, 2);

    // Case 10 (R3 M1): Validated submission paused BEFORE mailbox append while
    // the child enters SessionStatus::Error without prose.
    // (a) Calling cancel_delegation must NOT settle a false zero-finding Failed
    //     on its initial refresh; it must defer failure settlement and cancel
    //     fail-closed (findings_incomplete == Some(true), no Findings: - None).
    // (b) Polling without cancel must defer failure settlement until the
    //     in-flight submission commits and promotes the validated High finding.
    let (err_cancel_state, _err_cancel_sender, err_cancel_parent) = mailbox_test_state();
    let (err_cancel_id, err_cancel_child) =
        install_required_review_delegation(&err_cancel_state, &err_cancel_parent);
    err_cancel_state
        .create_delegation_wait(
            &err_cancel_parent,
            CreateDelegationWaitRequest {
                delegation_ids: vec![err_cancel_id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("In-flight error cancel fan-in".to_owned()),
            },
        )
        .expect("error-cancel wait should be scheduled");
    let mut err_cancel_req = structured_review_request();
    err_cancel_req.findings = vec![SubmitDelegationReviewFinding {
        severity: "High".to_owned(),
        file: Some("src/error_race.rs".to_owned()),
        line: Some(12),
        message: "High finding in flight when child enters Error.".to_owned(),
    }];
    let validated_err_cancel = err_cancel_state
        .validate_delegation_review_submission(&err_cancel_child, err_cancel_req)
        .expect("submission should validate before child error");
    {
        let mut inner = err_cancel_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&err_cancel_child)
            .expect("error-cancel child should exist");
        inner
            .session_mut_by_index(child_index)
            .expect("error-cancel child should be mutable")
            .session
            .status = SessionStatus::Error;
    }
    let err_canceled = err_cancel_state
        .cancel_delegation(&err_cancel_parent, &err_cancel_id)
        .expect("cancel while child is Error and submission is in flight should settle Canceled");
    assert_eq!(err_canceled.delegation.status, DelegationStatus::Canceled);
    let err_cancel_result = err_canceled
        .delegation
        .result
        .as_ref()
        .expect("canceled delegation should carry compact result");
    assert_eq!(err_cancel_result.findings_incomplete, Some(true));
    assert_eq!(err_cancel_result.original_output_unavailable, Some(true));
    let err_cancel_fan_in = find_fan_in_prompt(
        &err_cancel_state,
        &err_cancel_parent,
        "In-flight error cancel fan-in",
    );
    assert!(err_cancel_fan_in.contains("Findings incomplete."));
    assert!(!err_cancel_fan_in.contains("Findings:\n- None"));
    drop(validated_err_cancel);

    let (err_promote_state, _err_promote_sender, err_promote_parent) = mailbox_test_state();
    let (err_promote_id, err_promote_child) =
        install_required_review_delegation(&err_promote_state, &err_promote_parent);
    err_promote_state
        .create_delegation_wait(
            &err_promote_parent,
            CreateDelegationWaitRequest {
                delegation_ids: vec![err_promote_id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("In-flight error promote fan-in".to_owned()),
            },
        )
        .expect("error-promote wait should be scheduled");
    let mut err_promote_req = structured_review_request();
    err_promote_req.findings = vec![SubmitDelegationReviewFinding {
        severity: "High".to_owned(),
        file: Some("src/promote_race.rs".to_owned()),
        line: Some(99),
        message: "High finding promoted after deferred error refresh.".to_owned(),
    }];
    let validated_err_promote = err_promote_state
        .validate_delegation_review_submission(&err_promote_child, err_promote_req)
        .expect("submission should validate before child error");
    {
        let mut inner = err_promote_state
            .inner
            .lock()
            .expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&err_promote_child)
            .expect("error-promote child should exist");
        inner
            .session_mut_by_index(child_index)
            .expect("error-promote child should be mutable")
            .session
            .status = SessionStatus::Error;
    }
    let polled_while_in_flight = err_promote_state
        .get_delegation(&err_promote_parent, &err_promote_id)
        .expect("poll during in-flight submission should succeed");
    assert_eq!(
        polled_while_in_flight.delegation.status,
        DelegationStatus::Running,
        "poll must defer unstructured Failed settlement while validated submission is in flight"
    );
    err_promote_state
        .persist_validated_delegation_review_submission(&validated_err_promote)
        .expect("resuming in-flight submission should commit and promote");
    drop(validated_err_promote);
    let err_promote_fan_in = find_fan_in_prompt(
        &err_promote_state,
        &err_promote_parent,
        "In-flight error promote fan-in",
    );
    assert!(err_promote_fan_in.contains("High finding promoted after deferred error refresh."));
    assert!(!err_promote_fan_in.contains("Findings:\n- None"));

    // Case 11 (R3 M2): Legacy retained Failed Reviewer snapshot (signed without
    // confirmed_no_output, storing findings_incomplete: Some(false) and no raw
    // output) must normalize findings_incomplete to Some(true) and
    // original_output_unavailable to Some(true) on exact submissionAttempt +
    // resultId reads while preserving the exact retained result_id; whereas a
    // newly retained confirmed-no-output Failed Reviewer keeps Some(false).
    let (legacy_failed_state, _legacy_failed_sender, legacy_failed_parent) = mailbox_test_state();
    let (legacy_failed_id, legacy_failed_child) =
        install_required_review_delegation(&legacy_failed_state, &legacy_failed_parent);
    {
        let mut inner = legacy_failed_state
            .inner
            .lock()
            .expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&legacy_failed_child)
            .expect("legacy failed child should exist");
        inner
            .session_mut_by_index(child_index)
            .expect("legacy failed child should be mutable")
            .session
            .status = SessionStatus::Error;
        let index = inner
            .find_delegation_index(&legacy_failed_id)
            .expect("legacy failed reviewer should exist");
        refresh_delegation_from_child_locked(&mut inner, index);
    }
    let (confirmed_snap, confirmed_id) = legacy_failed_state
        .retain_review_attempt(&legacy_failed_parent, &legacy_failed_id, 1)
        .expect("confirmed empty failure should retain");
    assert_eq!(confirmed_snap.confirmed_no_output, Some(true));
    let confirmed_selected = legacy_failed_state
        .get_delegation_result_selected(
            &legacy_failed_parent,
            &legacy_failed_id,
            &DelegationResultSelection {
                submission_attempt: Some(1),
                result_id: Some(confirmed_id.clone()),
            },
        )
        .expect("confirmed empty retained read should succeed");
    assert_eq!(confirmed_selected.result.findings_incomplete, Some(false));
    assert_eq!(
        confirmed_selected.result.original_output_unavailable,
        Some(true)
    );
    // Replace the retained custody slot in SQLite with a pre-Wave-11 snapshot
    // (confirmed_no_output: None, findings_incomplete: Some(false), raw_output: None).
    let slot_key = review_attempt_key(&legacy_failed_id, 1);
    let saved_slot_row = legacy_failed_state
        .mailbox_store
        .read_idempotent_message(&legacy_failed_child, &slot_key)
        .expect("slot read should succeed")
        .expect("retained slot should exist");
    let auth_key = legacy_failed_state
        .mailbox_store
        .review_attempt_auth_key(false)
        .expect("auth key read should succeed")
        .expect("auth key should exist");
    let mut legacy_slot: ReviewCustodySlot =
        decode_review_value(&saved_slot_row.body, &auth_key).expect("slot decode should succeed");
    let mut legacy_snap = confirmed_snap.clone();
    legacy_snap.confirmed_no_output = None;
    legacy_snap.result.findings_incomplete = Some(false);
    legacy_snap.result.original_output_unavailable = None;
    legacy_snap.raw_output = None;
    legacy_snap.provenance.raw_output_available = false;
    let legacy_candidate: SignedReviewAttempt = serde_json::from_str(
        &encode_review_value(&legacy_snap, &auth_key).expect("legacy snapshot encode"),
    )
    .expect("signed legacy candidate");
    let legacy_failed_result_id = review_candidate_id(&legacy_candidate).expect("legacy result id");
    legacy_slot.candidate = Some(legacy_candidate);
    if let Some(publication) = legacy_slot.publication.as_mut() {
        publication.result_id = legacy_failed_result_id.clone();
    }
    let updated_slot_body =
        encode_review_value(&legacy_slot, &auth_key).expect("legacy slot encode");
    legacy_failed_state
        .mailbox_store
        .connection()
        .expect("mailbox sqlite connection")
        .execute(
            "UPDATE mailbox_messages SET body=?2 WHERE id=?1",
            rusqlite::params![saved_slot_row.message_id, updated_slot_body],
        )
        .expect("legacy slot update should succeed");
    let legacy_failed_selected = legacy_failed_state
        .get_delegation_result_selected(
            &legacy_failed_parent,
            &legacy_failed_id,
            &DelegationResultSelection {
                submission_attempt: Some(1),
                result_id: Some(legacy_failed_result_id.clone()),
            },
        )
        .expect("exact pinned read of legacy retained Failed Reviewer must succeed");
    assert_eq!(
        legacy_failed_selected.result_id.as_deref(),
        Some(legacy_failed_result_id.as_str()),
        "normalization must preserve the exact retained resultId"
    );
    assert_eq!(
        legacy_failed_selected.result.findings_incomplete,
        Some(true),
        "legacy retained Failed Reviewer without confirmed_no_output must not certify false"
    );
    assert_eq!(
        legacy_failed_selected.result.original_output_unavailable,
        Some(true)
    );
    assert_eq!(
        legacy_failed_selected
            .review_attempt_provenance
            .as_ref()
            .map(|p| p.raw_output_available),
        Some(false)
    );

    // Case 12 (R3 M3): Cold-transcript unstructured failed Reviewer fan-in must
    // pin submissionAttempt and require reviewAttemptProvenance.rawOutputAvailable
    // + resultId in BOTH Evidence and Findings incomplete, keeping the cold-window
    // caveat and never emitting bare unpinned outputOffset/outputLimit or
    // promising summaryFallback: true on a pinned raw page.
    let (cold_state, _cold_sender, cold_parent) = mailbox_test_state();
    let (cold_id, cold_child) = install_required_review_delegation(&cold_state, &cold_parent);
    {
        let mut inner = cold_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&cold_child)
            .expect("cold child should exist");
        let msg_id = inner.next_message_id();
        push_message_on_record(
            &mut inner.sessions[child_index],
            Message::Text {
                attachments: Vec::new(),
                id: msg_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: high_packet.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        let index = inner
            .find_delegation_index(&cold_id)
            .expect("cold reviewer should exist");
        mark_delegation_failed_locked(&mut inner, index, "Reviewer exited after prose.");
        // Evict the resident window so child_window_is_cold == true (ColdUnchecked).
        let child = inner
            .session_mut_by_index(child_index)
            .expect("cold child should be mutable");
        child.session.messages.clear();
        child.message_start_index = 1;
        child.session.message_count = 2;
    }
    let cold_wait = DelegationWaitRecord {
        id: "wait-cold-unstructured-reviewer".to_owned(),
        parent_session_id: cold_parent.clone(),
        delegation_ids: vec![cold_id.clone()],
        mode: DelegationWaitMode::All,
        created_at: stamp_now(),
        title: Some("Cold unstructured failed reviewer".to_owned()),
    };
    let (cold_prompt, _) = {
        let inner = cold_state.inner.lock().expect("state mutex poisoned");
        delegation_wait_resume_prompt_locked(&inner, &cold_wait).expect("cold fan-in should render")
    };
    assert!(
        cold_prompt.contains("cold on disk (not checked during fan-in); fetch that pinned compact result first, check `reviewAttemptProvenance.rawOutputAvailable`, and only when raw output is available pass its `resultId` alongside `submissionAttempt`"),
        "cold unstructured Reviewer Evidence line must require pinned compact-first rawOutputAvailable + resultId: {cold_prompt}"
    );
    assert!(
        cold_prompt.contains(&format!(
            "- Findings incomplete. Child session `{cold_child}` has a cold transcript (not checked during fan-in); fetch `{{\"delegationId\":\"{cold_id}\",\"submissionAttempt\":1}}` first"
        )),
        "cold unstructured Reviewer Findings incomplete line must pin submissionAttempt: {cold_prompt}"
    );
    assert!(
        !cold_prompt.contains(&format!(
            "{{\"delegationId\":\"{cold_id}\",\"outputOffset\":0,\"outputLimit\":4096}}"
        )),
        "cold unstructured Reviewer must not emit unpinned delegationId + outputOffset/outputLimit: {cold_prompt}"
    );
    assert!(
        !cold_prompt.contains("`summaryFallback: true`"),
        "cold pinned Reviewer must not promise summaryFallback: true on a pinned raw page: {cold_prompt}"
    );

    // Case 13 (R4 M1): Queued unstarted Reviewer follow-up must reject new
    // structured review submissions before its first turn starts; and if a
    // provisional submission is already present when canceled_before_start runs,
    // cancellation and fan-in must fail closed instead of certifying Findings: None.
    let (queued_state, _queued_sender, queued_parent) = mailbox_test_state();
    let (queued_id, queued_child) =
        install_required_review_delegation(&queued_state, &queued_parent);
    queued_state
        .create_delegation_wait(
            &queued_parent,
            CreateDelegationWaitRequest {
                delegation_ids: vec![queued_id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Queued follow-up cancel with provisional submission".to_owned()),
            },
        )
        .expect("queued wait should be scheduled");
    {
        let mut inner = queued_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&queued_child)
            .expect("queued child should exist");
        let queued_prompt_id = "queued-followup-prompt-2".to_owned();
        inner.sessions[child_index]
            .queued_prompts
            .push_back(QueuedPromptRecord {
                engram_ordinary_handoff: false,
                promoted_message_index: None,
                promotion_disposition_known: true,
                engram_waiting: false,
                engram_bind: None,
                engram_evaluate: None,
                engram_interrupted: false,
                source: QueuedPromptSource::User,
                attachments: Vec::new(),
                pending_prompt: PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    id: queued_prompt_id.clone(),
                    attachments: Vec::new(),
                    timestamp: stamp_now(),
                    text: "Attempt 2 prompt waiting behind project reset.".to_owned(),
                    expanded_text: None,
                    source: None,
                },
            });
        let index = inner
            .find_delegation_index(&queued_id)
            .expect("queued delegation should exist");
        inner.delegations[index].queued_followup_prompt_id = Some(queued_prompt_id);
    }
    let mut queued_req = structured_review_request();
    queued_req.findings = vec![SubmitDelegationReviewFinding {
        severity: "High".to_owned(),
        file: Some("src/queued.rs".to_owned()),
        line: Some(10),
        message: "Submission while queued attempt has not started.".to_owned(),
    }];
    let rejected_before_start = queued_state
        .submit_delegation_review_result(&queued_child, queued_req.clone())
        .expect_err("submission before queued follow-up starts must be rejected");
    assert_eq!(rejected_before_start.status, StatusCode::CONFLICT);
    // Even if a pre-existing provisional result is already on the record when
    // canceled_before_start runs, it must fail closed rather than certify zero findings.
    {
        let mut inner = queued_state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_delegation_index(&queued_id)
            .expect("queued delegation should exist");
        inner.delegations[index].submitted_review_result = Some(Box::new(DelegationResult {
            base_revision: None,
            worktree_path: None,
            worker_output_unavailable: None,
            original_output_unavailable: None,
            reviewer_mcp_observations: Vec::new(),
            delegation_id: queued_id.clone(),
            child_session_id: queued_child.clone(),
            status: DelegationStatus::Completed,
            summary: "Pre-existing provisional High submission.".to_owned(),
            findings: vec![DelegationFinding {
                severity: "High".to_owned(),
                file: Some("src/queued.rs".to_owned()),
                line: Some(10),
                message: "Pre-existing provisional High finding.".to_owned(),
            }],
            findings_incomplete: Some(false),
            changed_files: Vec::new(),
            observed_workspace_changes: Vec::new(),
            observed_workspace_changes_omitted: 0,
            files_inspected: Vec::new(),
            commands_run: Vec::new(),
            notes: Vec::new(),
        }));
        let _ = mark_delegation_canceled_with_options_locked(
            &mut inner,
            index,
            Some(FOLLOWUP_CANCELED_BEFORE_START_SUMMARY.to_owned()),
            true,
        );
        let wait_refresh = refresh_delegation_waits_locked(&mut inner);
        let revision = queued_state.commit_locked(&mut inner).expect("commit");
        queued_state.enqueue_delegation_refresh_locked(
            &inner,
            revision,
            None,
            &DetachedDelegationChildRuntime::default(),
            &wait_refresh,
        );
        drop(inner);
        queued_state.publish_delegation_refresh_side_effects(
            revision,
            None,
            DetachedDelegationChildRuntime::default(),
            wait_refresh,
        );
    }
    let queued_compact = queued_state
        .get_delegation_result(&queued_parent, &queued_id)
        .expect("canceled queued delegation with provisional submission must be readable");
    assert_eq!(queued_compact.result.findings_incomplete, Some(true));
    assert_eq!(
        queued_compact.result.original_output_unavailable,
        Some(true)
    );
    let queued_fan_in = find_fan_in_prompt(
        &queued_state,
        &queued_parent,
        "Queued follow-up cancel with provisional submission",
    );
    assert!(queued_fan_in.contains("Findings incomplete."));
    assert!(!queued_fan_in.contains("Findings:\n- None"));

    // Case 14 (R4 M2): Historical retained Failed Reviewer snapshot that carries
    // submission == "validated" + a High-bearing original_submission_body that
    // was NEVER promoted into snapshot.result (which has findings: [] and
    // findings_incomplete: Some(false)) must normalize findings_incomplete to
    // Some(true) on exact submissionAttempt + resultId reads while preserving
    // the exact retained result_id.
    let (unpromoted_state, _unpromoted_sender, unpromoted_parent) = mailbox_test_state();
    let (unpromoted_id, unpromoted_child) =
        install_required_review_delegation(&unpromoted_state, &unpromoted_parent);
    let mut high_envelope_req = structured_review_request();
    high_envelope_req.findings = vec![SubmitDelegationReviewFinding {
        severity: "High".to_owned(),
        file: Some("src/unpromoted.rs".to_owned()),
        line: Some(55),
        message: "Validated envelope High finding never promoted into retained Failed cut."
            .to_owned(),
    }];
    let validated_unpromoted = unpromoted_state
        .validate_delegation_review_submission(&unpromoted_child, high_envelope_req)
        .expect("envelope should validate");
    let unpromoted_envelope_json =
        serde_json::to_string(&validated_unpromoted.envelope).expect("envelope JSON");
    drop(validated_unpromoted);
    {
        let mut inner = unpromoted_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&unpromoted_child)
            .expect("unpromoted child should exist");
        inner
            .session_mut_by_index(child_index)
            .expect("unpromoted child should be mutable")
            .session
            .status = SessionStatus::Error;
        let index = inner
            .find_delegation_index(&unpromoted_id)
            .expect("unpromoted delegation should exist");
        refresh_delegation_from_child_locked(&mut inner, index);
    }
    let (base_snap, _) = unpromoted_state
        .retain_review_attempt(&unpromoted_parent, &unpromoted_id, 1)
        .expect("initial retain should succeed");
    let unpromoted_slot_key = review_attempt_key(&unpromoted_id, 1);
    let unpromoted_slot_row = unpromoted_state
        .mailbox_store
        .read_idempotent_message(&unpromoted_child, &unpromoted_slot_key)
        .expect("slot read should succeed")
        .expect("retained slot should exist");
    let unpromoted_key = unpromoted_state
        .mailbox_store
        .review_attempt_auth_key(false)
        .expect("auth key read")
        .expect("auth key exists");
    let mut unpromoted_slot: ReviewCustodySlot =
        decode_review_value(&unpromoted_slot_row.body, &unpromoted_key).expect("slot decode");
    let mut unpromoted_snap_val =
        serde_json::to_value(&base_snap).expect("snapshot should serialize to Value");
    let obj = unpromoted_snap_val
        .as_object_mut()
        .expect("snapshot JSON object");
    obj.remove("confirmedNoOutput");
    obj.remove("structuredResultPromoted");
    obj.insert(
        "originalSubmissionBody".to_owned(),
        serde_json::Value::String(unpromoted_envelope_json),
    );
    obj.get_mut("provenance")
        .and_then(serde_json::Value::as_object_mut)
        .expect("provenance object")
        .insert(
            "submission".to_owned(),
            serde_json::Value::String("validated".to_owned()),
        );
    obj.get_mut("result")
        .and_then(serde_json::Value::as_object_mut)
        .expect("result object")
        .insert(
            "findingsIncomplete".to_owned(),
            serde_json::Value::Bool(false),
        );
    let unpromoted_snap: ReviewAttemptSnapshot =
        serde_json::from_value(unpromoted_snap_val).expect("legacy unpromoted snapshot");
    let unpromoted_candidate: SignedReviewAttempt = serde_json::from_str(
        &encode_review_value(&unpromoted_snap, &unpromoted_key).expect("encode unpromoted"),
    )
    .expect("signed candidate");
    let unpromoted_result_id =
        review_candidate_id(&unpromoted_candidate).expect("unpromoted result id");
    unpromoted_slot.candidate = Some(unpromoted_candidate);
    if let Some(publication) = unpromoted_slot.publication.as_mut() {
        publication.result_id = unpromoted_result_id.clone();
    }
    let unpromoted_slot_body =
        encode_review_value(&unpromoted_slot, &unpromoted_key).expect("encode slot");
    unpromoted_state
        .mailbox_store
        .connection()
        .expect("sqlite connection")
        .execute(
            "UPDATE mailbox_messages SET body=?2 WHERE id=?1",
            rusqlite::params![unpromoted_slot_row.message_id, unpromoted_slot_body],
        )
        .expect("slot update should succeed");
    let unpromoted_selected = unpromoted_state
        .get_delegation_result_selected(
            &unpromoted_parent,
            &unpromoted_id,
            &DelegationResultSelection {
                submission_attempt: Some(1),
                result_id: Some(unpromoted_result_id.clone()),
            },
        )
        .expect("exact pinned read of legacy unpromoted Failed snapshot must succeed");
    assert_eq!(
        unpromoted_selected.result_id.as_deref(),
        Some(unpromoted_result_id.as_str()),
        "exact retained resultId must be preserved"
    );
    assert_eq!(
        unpromoted_selected.result.findings_incomplete,
        Some(true),
        "unpromoted validated envelope on legacy Failed snapshot must normalize findings_incomplete to Some(true)"
    );
    assert_eq!(
        unpromoted_selected.result.original_output_unavailable,
        Some(true)
    );

    // Case 15 (R5 M1): Removing a queued Reviewer follow-up via cancel_queued_prompt
    // when a prior-version High submission exists ONLY in the durable mailbox
    // (no provisional submitted_review_result, no in-flight guard) must probe the
    // mailbox off-lock and fail closed instead of publishing Findings: None.
    let (qremove_state, _qremove_sender, qremove_parent) = mailbox_test_state();
    let (qremove_id, qremove_child) =
        install_required_review_delegation(&qremove_state, &qremove_parent);
    qremove_state
        .create_delegation_wait(
            &qremove_parent,
            CreateDelegationWaitRequest {
                delegation_ids: vec![qremove_id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Queue removal with durable-only High submission".to_owned()),
            },
        )
        .expect("qremove wait should be scheduled");
    let mut qremove_req = structured_review_request();
    qremove_req.findings = vec![SubmitDelegationReviewFinding {
        severity: "High".to_owned(),
        file: Some("src/queue_remove.rs".to_owned()),
        line: Some(33),
        message: "Durable-only High finding before queued prompt removal.".to_owned(),
    }];
    let validated_qremove = qremove_state
        .validate_delegation_review_submission(&qremove_child, qremove_req)
        .expect("envelope should validate while started");
    let qremove_body = serde_json::to_string(&validated_qremove.envelope).expect("envelope JSON");
    qremove_state
        .mailbox_store
        .append_delegation_review_result(&MailboxAppendInput {
            sender_session_id: validated_qremove.child_session_id.clone(),
            sender_name: validated_qremove.sender_name.clone(),
            target_session_id: validated_qremove.parent_session_id.clone(),
            target_name: validated_qremove.target_name.clone(),
            topic: Some(DELEGATION_REVIEW_RESULT_TOPIC.to_owned()),
            state_stamp: Some(format!(
                "{}:{}",
                validated_qremove.delegation_id, validated_qremove.submission_attempt
            )),
            body: qremove_body,
            idempotency_key: delegation_review_result_idempotency_key(
                &validated_qremove.delegation_id,
                validated_qremove.submission_attempt,
            ),
        })
        .expect("durable mailbox append should commit");
    // Drop the live submission guard to model a restarted host with ONLY the
    // durable mailbox row and a queued unstarted follow-up prompt.
    drop(validated_qremove);
    let qremove_prompt_id = "queued-followup-durable-only".to_owned();
    {
        let mut inner = qremove_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&qremove_child)
            .expect("qremove child should exist");
        inner.sessions[child_index]
            .queued_prompts
            .push_back(QueuedPromptRecord {
                engram_ordinary_handoff: false,
                promoted_message_index: None,
                promotion_disposition_known: true,
                engram_waiting: false,
                engram_bind: None,
                engram_evaluate: None,
                engram_interrupted: false,
                source: QueuedPromptSource::User,
                attachments: Vec::new(),
                pending_prompt: PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    id: qremove_prompt_id.clone(),
                    attachments: Vec::new(),
                    timestamp: stamp_now(),
                    text: "Queued follow-up with durable-only submission.".to_owned(),
                    expanded_text: None,
                    source: None,
                },
            });
        let index = inner
            .find_delegation_index(&qremove_id)
            .expect("qremove delegation should exist");
        inner.delegations[index].queued_followup_prompt_id = Some(qremove_prompt_id.clone());
        assert!(inner.delegations[index].submitted_review_result.is_none());
        assert!(inner.in_flight_delegation_review_submissions.is_empty());
    }
    qremove_state
        .cancel_queued_prompt(&qremove_child, &qremove_prompt_id)
        .expect("cancel_queued_prompt should succeed");
    let qremove_compact = qremove_state
        .get_delegation_result(&qremove_parent, &qremove_id)
        .expect("canceled delegation should be readable");
    assert_eq!(qremove_compact.result.status, DelegationStatus::Canceled);
    assert_eq!(qremove_compact.result.findings_incomplete, Some(true));
    assert_eq!(
        qremove_compact.result.original_output_unavailable,
        Some(true)
    );
    let qremove_fan_in = find_fan_in_prompt(
        &qremove_state,
        &qremove_parent,
        "Queue removal with durable-only High submission",
    );
    assert!(qremove_fan_in.contains("Findings incomplete."));
    assert!(!qremove_fan_in.contains("Findings:\n- None"));

    // Case 16 (R5 M2): A Reviewer whose prompt has already been handed off to
    // the provider (no longer queued, no live hold, no HandingOff delivery) but
    // whose cached attempt.pending_start is still stale true before
    // sync_delegation_attempt_for_child_session runs must NOT get a false
    // not-started conflict on submit_delegation_review_result.
    let (stale_start_state, _stale_start_sender, stale_start_parent) = mailbox_test_state();
    let (stale_start_id, stale_start_child) =
        install_required_review_delegation(&stale_start_state, &stale_start_parent);
    {
        let mut inner = stale_start_state
            .inner
            .lock()
            .expect("state mutex poisoned");
        let index = inner
            .find_delegation_index(&stale_start_id)
            .expect("stale-start delegation should exist");
        inner.delegations[index].attempt.pending_start = true;
    }
    stale_start_state
        .submit_delegation_review_result(&stale_start_child, structured_review_request())
        .expect("stale cached pending_start after provider handoff must not reject submission");

    // Case 17 (R6 M1): Ordinary promoted Reviewer follow-up paused AFTER
    // prepare_turn_dispatch (queue removed, Active, no HandingOff receipt,
    // current-generation prepared handoff present) must REJECT a delayed
    // submission BEFORE the provider send, and ACCEPT it immediately AFTER
    // observe_provider_handoff clears the prepared handoff (even while cached
    // attempt.pending_start is still true).
    let (prepared_state, _prepared_sender, prepared_parent) = mailbox_test_state();
    let (prepared_id, prepared_child) =
        install_required_review_delegation(&prepared_state, &prepared_parent);
    {
        let mut inner = prepared_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&prepared_child)
            .expect("prepared child should exist");
        let child = inner
            .session_mut_by_index(child_index)
            .expect("prepared child should be mutable");
        child.session.status = SessionStatus::Active;
        child.active_turn_generation = 2;
        child.provider_handoff_observations.prepared = Some(ProviderHandoffPrompt {
            prompt_id: "promoted-ordinary-followup".to_owned(),
            source: QueuedPromptSource::User,
            turn_generation: 2,
        });
        let index = inner
            .find_delegation_index(&prepared_id)
            .expect("prepared delegation should exist");
        inner.delegations[index].attempt.pending_start = true;
    }
    let rejected_before_send = prepared_state
        .submit_delegation_review_result(&prepared_child, structured_review_request())
        .expect_err("delayed submission before provider send must be rejected");
    assert_eq!(rejected_before_send.status, StatusCode::CONFLICT);
    {
        let mut inner = prepared_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&prepared_child)
            .expect("prepared child should exist");
        let child = inner
            .session_mut_by_index(child_index)
            .expect("prepared child should be mutable");
        observe_provider_handoff(child, 2, true);
    }
    prepared_state
        .submit_delegation_review_result(&prepared_child, structured_review_request())
        .expect("submission after provider send must succeed even before pending_start sync");

    // Case 18 (R6 M2): Base-persisted canceled Reviewer follow-up whose summary
    // is FOLLOWUP_CANCELED_BEFORE_START_SUMMARY and findings_incomplete is None
    // while submitted_review_result holds a provisional High finding must
    // project findings_incomplete == Some(true) and original_output_unavailable
    // == Some(true) on compact reads and render Findings incomplete in fan-in
    // (never Findings: None).
    let (legacy_prov_state, _legacy_prov_sender, legacy_prov_parent) = mailbox_test_state();
    let (legacy_prov_id, legacy_prov_child) =
        install_required_review_delegation(&legacy_prov_state, &legacy_prov_parent);
    {
        let mut inner = legacy_prov_state
            .inner
            .lock()
            .expect("state mutex poisoned");
        let index = inner
            .find_delegation_index(&legacy_prov_id)
            .expect("legacy provisional delegation should exist");
        let record = &mut inner.delegations[index];
        record.status = DelegationStatus::Canceled;
        record.completed_at = Some(stamp_now());
        record.review_result_schema_version = None;
        record.attempt.failed_without_output = false;
        record.attempt.original_output_unavailable = false;
        record.submitted_review_result = Some(Box::new(DelegationResult {
            base_revision: None,
            worktree_path: None,
            worker_output_unavailable: None,
            original_output_unavailable: None,
            reviewer_mcp_observations: Vec::new(),
            delegation_id: legacy_prov_id.clone(),
            child_session_id: legacy_prov_child.clone(),
            status: DelegationStatus::Completed,
            summary: "Base-persisted provisional High review.".to_owned(),
            findings: vec![DelegationFinding {
                severity: "High".to_owned(),
                file: Some("src/legacy_prov.rs".to_owned()),
                line: Some(19),
                message: "High finding preserved on base-canceled follow-up.".to_owned(),
            }],
            findings_incomplete: Some(false),
            changed_files: Vec::new(),
            observed_workspace_changes: Vec::new(),
            observed_workspace_changes_omitted: 0,
            files_inspected: Vec::new(),
            commands_run: Vec::new(),
            notes: Vec::new(),
        }));
        record.result = Some(Box::new(DelegationResult {
            base_revision: None,
            worktree_path: None,
            worker_output_unavailable: None,
            original_output_unavailable: None,
            reviewer_mcp_observations: Vec::new(),
            delegation_id: legacy_prov_id.clone(),
            child_session_id: legacy_prov_child.clone(),
            status: DelegationStatus::Canceled,
            summary: FOLLOWUP_CANCELED_BEFORE_START_SUMMARY.to_owned(),
            findings: Vec::new(),
            findings_incomplete: None,
            changed_files: Vec::new(),
            observed_workspace_changes: Vec::new(),
            observed_workspace_changes_omitted: 0,
            files_inspected: Vec::new(),
            commands_run: Vec::new(),
            notes: Vec::new(),
        }));
    }
    let legacy_prov_compact = legacy_prov_state
        .get_delegation_result(&legacy_prov_parent, &legacy_prov_id)
        .expect("legacy provisional canceled follow-up must be readable");
    assert_eq!(legacy_prov_compact.result.findings_incomplete, Some(true));
    assert_eq!(
        legacy_prov_compact.result.original_output_unavailable,
        Some(true)
    );
    let legacy_prov_wait = DelegationWaitRecord {
        id: "wait-legacy-provisional-canceled-followup".to_owned(),
        parent_session_id: legacy_prov_parent.clone(),
        delegation_ids: vec![legacy_prov_id.clone()],
        mode: DelegationWaitMode::All,
        created_at: stamp_now(),
        title: Some("Legacy provisional canceled follow-up fan-in".to_owned()),
    };
    let (legacy_prov_prompt, _) = {
        let inner = legacy_prov_state
            .inner
            .lock()
            .expect("state mutex poisoned");
        delegation_wait_resume_prompt_locked(&inner, &legacy_prov_wait)
            .expect("legacy provisional fan-in should render")
    };
    assert!(legacy_prov_prompt.contains("Findings incomplete."));
    assert!(!legacy_prov_prompt.contains("Findings:\n- None"));

    // Case 19 (R7 M1): If the provider send FAILS (`observe_provider_handoff(..., false)`
    // clears `prepared` and records `EnqueueFailed` while the child still appears
    // Active before `record_rejected_turn_dispatch_with_federation` settles it),
    // a delayed submission for that generation must still be rejected.
    let (failed_send_state, _failed_send_sender, failed_send_parent) = mailbox_test_state();
    let (failed_send_id, failed_send_child) =
        install_required_review_delegation(&failed_send_state, &failed_send_parent);
    {
        let mut inner = failed_send_state
            .inner
            .lock()
            .expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&failed_send_child)
            .expect("failed-send child should exist");
        let child = inner
            .session_mut_by_index(child_index)
            .expect("failed-send child should be mutable");
        child.session.status = SessionStatus::Active;
        child.active_turn_generation = 2;
        child.provider_handoff_observations.prepared = Some(ProviderHandoffPrompt {
            prompt_id: "promoted-failed-send-followup".to_owned(),
            source: QueuedPromptSource::User,
            turn_generation: 2,
        });
        observe_provider_handoff(child, 2, false);
        assert!(child.provider_handoff_observations.prepared.is_none());
    }
    let rejected_after_failed_send = failed_send_state
        .submit_delegation_review_result(&failed_send_child, structured_review_request())
        .expect_err("delayed submission after EnqueueFailed must still be rejected");
    assert_eq!(rejected_after_failed_send.status, StatusCode::CONFLICT);
    let _ = failed_send_id;

    // Case 20 (R7 M2): Base-persisted unstarted canceled follow-up where attempt 1
    // left prose in the child transcript and attempt 2's durable envelope exists
    // in SQLite (unrecorded in primary state). The first paged read recovers the
    // durable envelope, marks findings_incomplete == Some(true), and MUST still
    // return summaryFallback == true instead of exposing attempt 1's prose.
    let (unstarted_rec_state, _unstarted_rec_sender, unstarted_rec_parent) = mailbox_test_state();
    let (unstarted_rec_id, unstarted_rec_child) =
        install_required_review_delegation(&unstarted_rec_state, &unstarted_rec_parent);
    let mut unstarted_rec_req = structured_review_request();
    unstarted_rec_req.findings = vec![SubmitDelegationReviewFinding {
        severity: "High".to_owned(),
        file: Some("src/unstarted_rec.rs".to_owned()),
        line: Some(88),
        message: "Durable attempt-2 High finding recovered on canceled unstarted follow-up."
            .to_owned(),
    }];
    let validated_unstarted_rec = unstarted_rec_state
        .validate_delegation_review_submission(&unstarted_rec_child, unstarted_rec_req)
        .expect("envelope should validate");
    let unstarted_rec_body =
        serde_json::to_string(&validated_unstarted_rec.envelope).expect("envelope JSON");
    unstarted_rec_state
        .mailbox_store
        .append_delegation_review_result(&MailboxAppendInput {
            sender_session_id: validated_unstarted_rec.child_session_id.clone(),
            sender_name: validated_unstarted_rec.sender_name.clone(),
            target_session_id: validated_unstarted_rec.parent_session_id.clone(),
            target_name: validated_unstarted_rec.target_name.clone(),
            topic: Some(DELEGATION_REVIEW_RESULT_TOPIC.to_owned()),
            state_stamp: Some(format!(
                "{}:{}",
                validated_unstarted_rec.delegation_id, validated_unstarted_rec.submission_attempt
            )),
            body: unstarted_rec_body,
            idempotency_key: delegation_review_result_idempotency_key(
                &validated_unstarted_rec.delegation_id,
                validated_unstarted_rec.submission_attempt,
            ),
        })
        .expect("durable envelope append should commit");
    drop(validated_unstarted_rec);
    {
        let mut inner = unstarted_rec_state
            .inner
            .lock()
            .expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&unstarted_rec_child)
            .expect("unstarted-rec child should exist");
        let msg_id = inner.next_message_id();
        push_message_on_record(
            &mut inner.sessions[child_index],
            Message::Text {
                attachments: Vec::new(),
                id: msg_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: "Attempt 1 prose that must NEVER leak through unstarted attempt 2."
                    .to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        let index = inner
            .find_delegation_index(&unstarted_rec_id)
            .expect("unstarted-rec delegation should exist");
        let record = &mut inner.delegations[index];
        record.status = DelegationStatus::Canceled;
        record.completed_at = Some(stamp_now());
        record.review_result_schema_version = None;
        record.submitted_review_result = None;
        record.attempt.failed_without_output = false;
        record.attempt.original_output_unavailable = false;
        record.result = Some(Box::new(DelegationResult {
            base_revision: None,
            worktree_path: None,
            worker_output_unavailable: None,
            original_output_unavailable: None,
            reviewer_mcp_observations: Vec::new(),
            delegation_id: unstarted_rec_id.clone(),
            child_session_id: unstarted_rec_child.clone(),
            status: DelegationStatus::Canceled,
            summary: FOLLOWUP_CANCELED_BEFORE_START_SUMMARY.to_owned(),
            findings: Vec::new(),
            findings_incomplete: None,
            changed_files: Vec::new(),
            observed_workspace_changes: Vec::new(),
            observed_workspace_changes_omitted: 0,
            files_inspected: Vec::new(),
            commands_run: Vec::new(),
            notes: Vec::new(),
        }));
    }
    let unstarted_rec_paged = unstarted_rec_state
        .get_delegation_result_output(&unstarted_rec_parent, &unstarted_rec_id, 0, 4096)
        .expect("paged read after durable recovery should return summary fallback");
    assert!(
        unstarted_rec_paged.summary_fallback,
        "recovering a durable envelope on an unstarted canceled follow-up must NOT expose attempt 1 prose"
    );
    assert_eq!(
        unstarted_rec_paged.output,
        FOLLOWUP_CANCELED_BEFORE_START_SUMMARY
    );
    let unstarted_rec_compact = unstarted_rec_state
        .get_delegation_result(&unstarted_rec_parent, &unstarted_rec_id)
        .expect("compact read should succeed");
    assert_eq!(unstarted_rec_compact.result.findings_incomplete, Some(true));
    assert_eq!(
        unstarted_rec_compact.result.original_output_unavailable,
        Some(true)
    );

    // Case 21 (R8 M1): Direct legacy cancel_delegation of an unstarted follow-up
    // (generic "Delegation canceled." summary, findings_incomplete: None,
    // original_output_unavailable: false) with attempt 1 prose in the child
    // transcript and a durable attempt 2 envelope in SQLite. Paging recovers
    // the durable envelope and fills findings_incomplete == Some(true), and MUST
    // preserve the legacy summary-only fence (`original_output_unavailable = true`,
    // `summaryFallback == true`) instead of exposing attempt 1 prose.
    let (direct_rec_state, _direct_rec_sender, direct_rec_parent) = mailbox_test_state();
    let (direct_rec_id, direct_rec_child) =
        install_required_review_delegation(&direct_rec_state, &direct_rec_parent);
    let mut direct_rec_req = structured_review_request();
    direct_rec_req.findings = vec![SubmitDelegationReviewFinding {
        severity: "High".to_owned(),
        file: Some("src/direct_rec.rs".to_owned()),
        line: Some(77),
        message: "Durable attempt-2 High finding recovered on directly canceled legacy follow-up."
            .to_owned(),
    }];
    let validated_direct_rec = direct_rec_state
        .validate_delegation_review_submission(&direct_rec_child, direct_rec_req)
        .expect("envelope should validate");
    let direct_rec_body =
        serde_json::to_string(&validated_direct_rec.envelope).expect("envelope JSON");
    direct_rec_state
        .mailbox_store
        .append_delegation_review_result(&MailboxAppendInput {
            sender_session_id: validated_direct_rec.child_session_id.clone(),
            sender_name: validated_direct_rec.sender_name.clone(),
            target_session_id: validated_direct_rec.parent_session_id.clone(),
            target_name: validated_direct_rec.target_name.clone(),
            topic: Some(DELEGATION_REVIEW_RESULT_TOPIC.to_owned()),
            state_stamp: Some(format!(
                "{}:{}",
                validated_direct_rec.delegation_id, validated_direct_rec.submission_attempt
            )),
            body: direct_rec_body,
            idempotency_key: delegation_review_result_idempotency_key(
                &validated_direct_rec.delegation_id,
                validated_direct_rec.submission_attempt,
            ),
        })
        .expect("durable envelope append should commit");
    drop(validated_direct_rec);
    {
        let mut inner = direct_rec_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&direct_rec_child)
            .expect("direct-rec child should exist");
        let msg_id = inner.next_message_id();
        push_message_on_record(
            &mut inner.sessions[child_index],
            Message::Text {
                attachments: Vec::new(),
                id: msg_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: "Attempt 1 prose that must NEVER leak through directly canceled legacy attempt 2."
                    .to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        let index = inner
            .find_delegation_index(&direct_rec_id)
            .expect("direct-rec delegation should exist");
        let record = &mut inner.delegations[index];
        record.status = DelegationStatus::Canceled;
        record.completed_at = Some(stamp_now());
        record.review_result_schema_version = None;
        record.submitted_review_result = None;
        record.attempt.failed_without_output = false;
        record.attempt.original_output_unavailable = false;
        record.result = Some(Box::new(DelegationResult {
            base_revision: None,
            worktree_path: None,
            worker_output_unavailable: None,
            original_output_unavailable: None,
            reviewer_mcp_observations: Vec::new(),
            delegation_id: direct_rec_id.clone(),
            child_session_id: direct_rec_child.clone(),
            status: DelegationStatus::Canceled,
            summary: "Delegation canceled.".to_owned(),
            findings: Vec::new(),
            findings_incomplete: None,
            changed_files: Vec::new(),
            observed_workspace_changes: Vec::new(),
            observed_workspace_changes_omitted: 0,
            files_inspected: Vec::new(),
            commands_run: Vec::new(),
            notes: Vec::new(),
        }));
    }
    let direct_rec_paged = direct_rec_state
        .get_delegation_result_output(&direct_rec_parent, &direct_rec_id, 0, 4096)
        .expect("paged read after durable recovery on direct legacy cancel must return summary fallback");
    assert!(
        direct_rec_paged.summary_fallback,
        "recovering a durable envelope on a directly canceled legacy follow-up must NOT expose attempt 1 prose"
    );
    assert_eq!(direct_rec_paged.output, "Delegation canceled.");
    let direct_rec_compact = direct_rec_state
        .get_delegation_result(&direct_rec_parent, &direct_rec_id)
        .expect("compact read should succeed");
    assert_eq!(direct_rec_compact.result.findings_incomplete, Some(true));
    assert_eq!(
        direct_rec_compact.result.original_output_unavailable,
        Some(true)
    );

    // Case 22 (R9 M1): An unstarted Reviewer follow-up that fails during
    // delayed queue promotion (before its prompt reaches the child transcript)
    // must record confirmed no output and unavailable original output so
    // default paging returns summary fallback, compact projection reports
    // findingsIncomplete=false + originalOutputUnavailable=true, and exact
    // retained attempt capture never signs attempt 1 prose as attempt 2 output.
    let (unstarted_fail_state, _, unstarted_fail_parent) = mailbox_test_state();
    let (unstarted_fail_id, unstarted_fail_child) =
        install_required_review_delegation(&unstarted_fail_state, &unstarted_fail_parent);
    unstarted_fail_state
        .submit_delegation_review_result(
            &unstarted_fail_child,
            SubmitDelegationReviewResultRequest {
                schema_version: DELEGATION_REVIEW_RESULT_SCHEMA_VERSION,
                status: DelegationStatus::Completed,
                summary: "Attempt 1 completed cleanly.".to_owned(),
                findings: Vec::new(),
                files_inspected: vec!["src/delegations.rs".to_owned()],
                commands_run: Vec::new(),
                notes: Vec::new(),
                suggested_tracker_updates: Vec::new(),
            },
        )
        .expect("attempt 1 structured submission should succeed");
    let attempt1_sentinel = "ATTEMPT-1-PROSE-SENTINEL: must never leak as unstarted attempt 2.";
    finish_delegation_child_with_assistant_text(
        &unstarted_fail_state,
        &unstarted_fail_child,
        attempt1_sentinel,
    );
    unstarted_fail_state
        .refresh_delegation_for_child_session(&unstarted_fail_child)
        .expect("attempt 1 completion refresh should succeed");
    let unstarted_fail_project = {
        let mut inner = unstarted_fail_state
            .inner
            .lock()
            .expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&unstarted_fail_child)
            .expect("child should exist");
        let root = unstarted_fail_state
            .test_temp_root
            .as_ref()
            .expect("temp root")
            .path()
            .to_string_lossy()
            .into_owned();
        let project = inner
            .create_project(
                Some("Unstarted follow-up fail reset".to_owned()),
                root,
                default_local_remote_id(),
            )
            .id;
        inner
            .session_mut_by_index(child_index)
            .expect("child should be mutable")
            .session
            .project_id = Some(project.clone());
        assert!(inner.engram_project_resets.claim(&project).is_some());
        let parent_index = inner
            .find_session_index(&unstarted_fail_parent)
            .expect("parent should exist");
        inner.sessions[parent_index].session.status = SessionStatus::Active;
        project
    };
    let queued_followup = unstarted_fail_state
        .followup_delegation(
            &unstarted_fail_parent,
            &unstarted_fail_id,
            "Attempt 2 queued follow-up.".to_owned(),
        )
        .expect("attempt 2 follow-up should queue behind active project reset");
    assert_eq!(queued_followup.delegation.status, DelegationStatus::Running);
    assert_eq!(
        queued_followup.delegation.review_result_submission_attempt,
        2
    );
    unstarted_fail_state
        .create_delegation_wait(
            &unstarted_fail_parent,
            CreateDelegationWaitRequest {
                delegation_ids: vec![unstarted_fail_id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Unstarted failed follow-up wait".to_owned()),
            },
        )
        .expect("wait should register");
    {
        let mut inner = unstarted_fail_state
            .inner
            .lock()
            .expect("state mutex poisoned");
        let generation = inner
            .engram_project_resets
            .owners
            .get(&unstarted_fail_project)
            .copied()
            .expect("reset generation should exist");
        assert!(
            inner
                .engram_project_resets
                .release(&unstarted_fail_project, generation)
        );
    }
    let start_err = unstarted_fail_state
        .start_next_queued_turn_off_lock(&unstarted_fail_child, true, false)
        .err()
        .expect("delayed runtime start must fail in spawn-disabled fixture");
    assert!(format!("{start_err:#}").contains("spawn"), "{start_err:#}");
    let unstarted_fail_compact = unstarted_fail_state
        .get_delegation_result(&unstarted_fail_parent, &unstarted_fail_id)
        .expect("compact result should be readable after unstarted follow-up start failure");
    assert_eq!(
        unstarted_fail_compact.result.status,
        DelegationStatus::Failed
    );
    assert_eq!(
        unstarted_fail_compact.result.findings_incomplete,
        Some(false),
        "unstarted failed follow-up must certify zero attempt-2 findings"
    );
    assert_eq!(
        unstarted_fail_compact.result.original_output_unavailable,
        Some(true),
        "unstarted failed follow-up must report original output unavailable"
    );
    let unstarted_fail_paged = unstarted_fail_state
        .get_delegation_result_output(&unstarted_fail_parent, &unstarted_fail_id, 0, 4096)
        .expect("paged output should fall back to failure summary");
    assert!(
        unstarted_fail_paged.summary_fallback,
        "unstarted failed follow-up must return summaryFallback=true instead of attempt 1 prose"
    );
    assert!(
        !unstarted_fail_paged.output.contains(attempt1_sentinel),
        "default paged output must never expose attempt 1 prose: {}",
        unstarted_fail_paged.output
    );
    let (unstarted_fail_snap, unstarted_fail_result_id) = unstarted_fail_state
        .retain_review_attempt(&unstarted_fail_parent, &unstarted_fail_id, 2)
        .expect("retaining failed attempt 2 should succeed");
    assert!(
        unstarted_fail_snap.raw_output.is_none(),
        "retained snapshot for unstarted failed attempt 2 must never sign attempt 1 prose as raw output"
    );
    assert!(!unstarted_fail_snap.provenance.raw_output_available);
    let unstarted_fail_selected = unstarted_fail_state
        .get_delegation_result_selected(
            &unstarted_fail_parent,
            &unstarted_fail_id,
            &DelegationResultSelection {
                submission_attempt: Some(2),
                result_id: Some(unstarted_fail_result_id.clone()),
            },
        )
        .expect("exact retained selector read for attempt 2 should succeed");
    assert_eq!(
        unstarted_fail_selected.result.findings_incomplete,
        Some(false)
    );
    assert_eq!(
        unstarted_fail_selected.result.original_output_unavailable,
        Some(true)
    );
    let retained_output_err = unstarted_fail_state
        .get_delegation_result_output_selected(
            &unstarted_fail_parent,
            &unstarted_fail_id,
            0,
            4096,
            &DelegationResultSelection {
                submission_attempt: Some(2),
                result_id: Some(unstarted_fail_result_id),
            },
        )
        .expect_err("retained raw output read for unstarted failed attempt 2 must fail with 404");
    assert_eq!(retained_output_err.status, StatusCode::NOT_FOUND);
    let unstarted_fail_fan_in = find_fan_in_prompt(
        &unstarted_fail_state,
        &unstarted_fail_parent,
        "Unstarted failed follow-up wait",
    );
    assert!(
        !unstarted_fail_fan_in.contains(attempt1_sentinel),
        "fan-in must never expose attempt 1 prose: {unstarted_fail_fan_in}"
    );
    assert!(
        !unstarted_fail_fan_in.contains("For full output add"),
        "fan-in must not direct reader to attempt 1 prose as attempt 2 raw output: {unstarted_fail_fan_in}"
    );

    // Case 23 (R10 M1): Base-written durable High submission committed to the
    // mailbox for a queued unstarted Reviewer attempt 2 must prevent before-start
    // failure settlement from certifying zero findings or consuming the parent
    // wait with `Findings: None`, and a subsequent compact read recovers the
    // durable High finding.
    let (dur_fail_state, _, dur_fail_parent) = mailbox_test_state();
    let (dur_fail_id, dur_fail_child) =
        install_required_review_delegation(&dur_fail_state, &dur_fail_parent);
    dur_fail_state
        .submit_delegation_review_result(
            &dur_fail_child,
            SubmitDelegationReviewResultRequest {
                schema_version: DELEGATION_REVIEW_RESULT_SCHEMA_VERSION,
                status: DelegationStatus::Completed,
                summary: "Attempt 1 done.".to_owned(),
                findings: Vec::new(),
                files_inspected: vec!["src/delegations.rs".to_owned()],
                commands_run: Vec::new(),
                notes: Vec::new(),
                suggested_tracker_updates: Vec::new(),
            },
        )
        .expect("attempt 1 structured submission should succeed");
    finish_delegation_child_with_assistant_text(
        &dur_fail_state,
        &dur_fail_child,
        "Attempt 1 prose before durable attempt-2 startup failure.",
    );
    dur_fail_state
        .refresh_delegation_for_child_session(&dur_fail_child)
        .expect("attempt 1 refresh should succeed");
    let dur_fail_project = {
        let mut inner = dur_fail_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&dur_fail_child)
            .expect("child should exist");
        let root = dur_fail_state
            .test_temp_root
            .as_ref()
            .expect("temp root")
            .path()
            .to_string_lossy()
            .into_owned();
        let project = inner
            .create_project(
                Some("Durable unstarted fail reset".to_owned()),
                root,
                default_local_remote_id(),
            )
            .id;
        inner
            .session_mut_by_index(child_index)
            .expect("child should be mutable")
            .session
            .project_id = Some(project.clone());
        assert!(inner.engram_project_resets.claim(&project).is_some());
        let parent_index = inner
            .find_session_index(&dur_fail_parent)
            .expect("parent should exist");
        inner.sessions[parent_index].session.status = SessionStatus::Active;
        project
    };
    dur_fail_state
        .followup_delegation(
            &dur_fail_parent,
            &dur_fail_id,
            "Attempt 2 queued follow-up with durable envelope.".to_owned(),
        )
        .expect("attempt 2 should queue behind project reset");
    // Simulate an envelope already committed to the mailbox on the base build
    // for attempt 2 before upgrade while the queued follow-up is still held.
    let dur_fail_env_body = serde_json::to_string(&DelegationReviewMailboxResult {
        schema_version: DELEGATION_REVIEW_RESULT_SCHEMA_VERSION,
        kind: DELEGATION_REVIEW_RESULT_KIND.to_owned(),
        delegation_id: dur_fail_id.clone(),
        child_session_id: dur_fail_child.clone(),
        submission_attempt: 2,
        status: DelegationStatus::Completed,
        summary: "Durable High finding on attempt 2.".to_owned(),
        findings: vec![DelegationFinding {
            severity: "High".to_owned(),
            file: Some("src/delegation_followup_admission.rs".to_owned()),
            line: Some(367),
            message: "Durable High finding must not be hidden by before-start failure.".to_owned(),
        }],
        files_inspected: vec!["src/delegation_followup_admission.rs".to_owned()],
        commands_run: Vec::new(),
        notes: Vec::new(),
        suggested_tracker_updates: Vec::new(),
    })
    .expect("serialize durable attempt-2 envelope");
    dur_fail_state
        .mailbox_store
        .append_delegation_review_result(&MailboxAppendInput {
            sender_session_id: dur_fail_child.clone(),
            sender_name: "Reviewer".to_owned(),
            target_session_id: dur_fail_parent.clone(),
            target_name: "Parent".to_owned(),
            topic: Some(DELEGATION_REVIEW_RESULT_TOPIC.to_owned()),
            state_stamp: Some(format!("{dur_fail_id}:2")),
            body: dur_fail_env_body,
            idempotency_key: delegation_review_result_idempotency_key(&dur_fail_id, 2),
        })
        .expect("durable attempt-2 envelope append should commit");
    dur_fail_state
        .create_delegation_wait(
            &dur_fail_parent,
            CreateDelegationWaitRequest {
                delegation_ids: vec![dur_fail_id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Durable envelope before-start failure wait".to_owned()),
            },
        )
        .expect("wait should register");
    {
        let mut inner = dur_fail_state.inner.lock().expect("state mutex poisoned");
        let generation = inner
            .engram_project_resets
            .owners
            .get(&dur_fail_project)
            .copied()
            .expect("reset generation should exist");
        assert!(
            inner
                .engram_project_resets
                .release(&dur_fail_project, generation)
        );
    }
    let dur_fail_err = dur_fail_state
        .start_next_queued_turn_off_lock(&dur_fail_child, true, false)
        .err()
        .expect("delayed runtime start must fail");
    assert!(
        format!("{dur_fail_err:#}").contains("spawn"),
        "{dur_fail_err:#}"
    );
    let dur_fail_fan_in = find_fan_in_prompt(
        &dur_fail_state,
        &dur_fail_parent,
        "Durable envelope before-start failure wait",
    );
    assert!(
        dur_fail_fan_in.contains("Findings incomplete."),
        "consumed parent wait must mark findings incomplete when a durable attempt-2 submission exists: {dur_fail_fan_in}"
    );
    assert!(
        !dur_fail_fan_in.contains("Findings:\n- None"),
        "consumed parent wait must NEVER report Findings: None when a durable High submission exists: {dur_fail_fan_in}"
    );
    let dur_fail_recovered = dur_fail_state
        .get_delegation_result(&dur_fail_parent, &dur_fail_id)
        .expect("subsequent compact read should recover the durable High submission");
    assert_eq!(dur_fail_recovered.result.findings.len(), 1);
    assert_eq!(dur_fail_recovered.result.findings[0].severity, "High");
    assert_eq!(
        dur_fail_recovered.result.original_output_unavailable,
        Some(true),
        "promoted structured result after before-start failure must keep originalOutputUnavailable=true"
    );
    let dur_fail_paged = dur_fail_state
        .get_delegation_result_output(&dur_fail_parent, &dur_fail_id, 0, 4096)
        .expect("paging after promotion must return summary fallback instead of attempt 1 prose");
    assert!(
        dur_fail_paged.summary_fallback,
        "paging promoted attempt-2 after before-start failure must return summaryFallback=true"
    );
    assert_eq!(dur_fail_paged.output, "Durable High finding on attempt 2.");
    let (dur_fail_snap, dur_fail_result_id) = dur_fail_state
        .retain_review_attempt(&dur_fail_parent, &dur_fail_id, 2)
        .expect("retaining promoted attempt 2 should succeed");
    assert!(
        dur_fail_snap.raw_output.is_none(),
        "retaining promoted attempt 2 after before-start failure must not capture attempt 1 prose"
    );
    assert!(!dur_fail_snap.provenance.raw_output_available);
    let dur_fail_selected = dur_fail_state
        .get_delegation_result_selected(
            &dur_fail_parent,
            &dur_fail_id,
            &DelegationResultSelection {
                submission_attempt: Some(2),
                result_id: Some(dur_fail_result_id.clone()),
            },
        )
        .expect("exact retained compact read for promoted before-start failure should succeed");
    assert_eq!(
        dur_fail_selected.result.original_output_unavailable,
        Some(true),
        "exact retained compact read must preserve originalOutputUnavailable=true across decode"
    );
    assert!(
        !dur_fail_selected
            .review_attempt_provenance
            .expect("provenance present")
            .raw_output_available
    );
    let dur_fail_retained_out = dur_fail_state
        .get_delegation_result_output_selected(
            &dur_fail_parent,
            &dur_fail_id,
            0,
            4096,
            &DelegationResultSelection {
                submission_attempt: Some(2),
                result_id: Some(dur_fail_result_id),
            },
        )
        .expect_err("retained raw output read for promoted before-start failure must return 404");
    assert_eq!(dur_fail_retained_out.status, StatusCode::NOT_FOUND);

    // Case 24 (R10 M2): A Reviewer follow-up (`submissionAttempt > 1`) that
    // already failed on the base build without Wave 11 provenance flags (and a
    // base-retained snapshot containing stale attempt-1 prose bytes) must be
    // fenced as unconfirmed attribution on both default paging and exact
    // retained delivery while preserving `resultId`.
    let (legacy_fup_state, _, legacy_fup_parent) = mailbox_test_state();
    let (legacy_fup_id, legacy_fup_child) =
        install_required_review_delegation(&legacy_fup_state, &legacy_fup_parent);
    let legacy_attempt1_prose =
        "LEGACY-ATTEMPT-1-PROSE: must never leak as attempt 2 on base-persisted failure.";
    {
        let mut inner = legacy_fup_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&legacy_fup_child)
            .expect("child should exist");
        let msg_id = inner.next_message_id();
        push_message_on_record(
            &mut inner.sessions[child_index],
            Message::Text {
                attachments: Vec::new(),
                id: msg_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: legacy_attempt1_prose.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        let index = inner
            .find_delegation_index(&legacy_fup_id)
            .expect("delegation should exist");
        let record = &mut inner.delegations[index];
        record.review_result_submission_attempt = 2;
        record.status = DelegationStatus::Failed;
        record.completed_at = Some(stamp_now());
        record.review_result_schema_version = None;
        record.submitted_review_result = None;
        record.attempt.failed_output_message_id = None;
        record.attempt.failed_without_output = false;
        record.attempt.original_output_unavailable = false;
        record.result = Some(Box::new(DelegationResult {
            base_revision: None,
            worktree_path: None,
            worker_output_unavailable: None,
            original_output_unavailable: None,
            reviewer_mcp_observations: Vec::new(),
            delegation_id: legacy_fup_id.clone(),
            child_session_id: legacy_fup_child.clone(),
            status: DelegationStatus::Failed,
            summary: "runtime spawn disabled in test fixture".to_owned(),
            findings: Vec::new(),
            findings_incomplete: Some(false),
            changed_files: Vec::new(),
            observed_workspace_changes: Vec::new(),
            observed_workspace_changes_omitted: 0,
            files_inspected: Vec::new(),
            commands_run: Vec::new(),
            notes: Vec::new(),
        }));
    }
    let legacy_fup_compact = legacy_fup_state
        .get_delegation_result(&legacy_fup_parent, &legacy_fup_id)
        .expect("compact read of legacy base failed follow-up should succeed");
    assert_eq!(legacy_fup_compact.result.findings_incomplete, Some(true));
    assert_eq!(
        legacy_fup_compact.result.original_output_unavailable,
        Some(true)
    );
    assert!(
        legacy_fup_compact.result.notes.iter().any(|note| note
            .contains("Current-attempt attribution is unconfirmed for this legacy failed record")
            && note.contains(&legacy_fup_child)),
        "compact notes should direct caller to transcript history with unconfirmed attribution: {:?}",
        legacy_fup_compact.result.notes
    );
    let legacy_fup_paged = legacy_fup_state
        .get_delegation_result_output(&legacy_fup_parent, &legacy_fup_id, 0, 4096)
        .expect("default paging of legacy base failed follow-up should return summary fallback");
    assert!(
        legacy_fup_paged.summary_fallback,
        "legacy base failed follow-up must return summaryFallback=true instead of attempt 1 prose"
    );
    assert_eq!(
        legacy_fup_paged.output,
        "runtime spawn disabled in test fixture"
    );
    // Also retain attempt 2 and rewrite its stored slot into a pre-Wave-11
    // base snapshot carrying stale attempt-1 rawOutput bytes (no confirmedNoOutput
    // or structuredResultPromoted fields) to verify exact selector normalization.
    let (legacy_fup_snap, _) = legacy_fup_state
        .retain_review_attempt(&legacy_fup_parent, &legacy_fup_id, 2)
        .expect("initial retain should succeed");
    let legacy_fup_slot_key = review_attempt_key(&legacy_fup_id, 1);
    let legacy_fup_slot_row = legacy_fup_state
        .mailbox_store
        .read_idempotent_message(&legacy_fup_child, &legacy_fup_slot_key)
        .expect("slot read")
        .expect("slot exists");
    let legacy_fup_key = legacy_fup_state
        .mailbox_store
        .review_attempt_auth_key(false)
        .expect("auth key read")
        .expect("auth key exists");
    let mut legacy_fup_slot: ReviewCustodySlot =
        decode_review_value(&legacy_fup_slot_row.body, &legacy_fup_key).expect("slot decode");
    let mut legacy_fup_snap_val =
        serde_json::to_value(&legacy_fup_snap).expect("serialize snapshot");
    let legacy_obj = legacy_fup_snap_val
        .as_object_mut()
        .expect("snapshot object");
    legacy_obj.remove("confirmedNoOutput");
    legacy_obj.remove("structuredResultPromoted");
    legacy_obj.insert(
        "rawOutput".to_owned(),
        serde_json::Value::String(legacy_attempt1_prose.to_owned()),
    );
    legacy_obj
        .get_mut("provenance")
        .and_then(serde_json::Value::as_object_mut)
        .expect("provenance object")
        .insert(
            "rawOutputAvailable".to_owned(),
            serde_json::Value::Bool(true),
        );
    legacy_obj
        .get_mut("result")
        .and_then(serde_json::Value::as_object_mut)
        .expect("result object")
        .insert(
            "findingsIncomplete".to_owned(),
            serde_json::Value::Bool(false),
        );
    legacy_obj
        .get_mut("result")
        .and_then(serde_json::Value::as_object_mut)
        .expect("result object")
        .remove("originalOutputUnavailable");
    let legacy_fup_snap: ReviewAttemptSnapshot =
        serde_json::from_value(legacy_fup_snap_val).expect("reparse legacy base failed snapshot");
    let legacy_fup_candidate: SignedReviewAttempt = serde_json::from_str(
        &encode_review_value(&legacy_fup_snap, &legacy_fup_key)
            .expect("sign legacy base failed snapshot"),
    )
    .expect("parse signed candidate");
    let legacy_fup_result_id =
        review_candidate_id(&legacy_fup_candidate).expect("compute legacy resultId");
    legacy_fup_slot.candidate = Some(legacy_fup_candidate);
    if let Some(publication) = legacy_fup_slot.publication.as_mut() {
        publication.result_id = legacy_fup_result_id.clone();
    }
    let legacy_fup_slot_body =
        encode_review_value(&legacy_fup_slot, &legacy_fup_key).expect("encode slot");
    legacy_fup_state
        .mailbox_store
        .connection()
        .expect("sqlite connection")
        .execute(
            "UPDATE mailbox_messages SET body=?2 WHERE id=?1",
            rusqlite::params![legacy_fup_slot_row.message_id, legacy_fup_slot_body],
        )
        .expect("slot update");
    let legacy_fup_selected = legacy_fup_state
        .get_delegation_result_selected(
            &legacy_fup_parent,
            &legacy_fup_id,
            &DelegationResultSelection {
                submission_attempt: Some(2),
                result_id: Some(legacy_fup_result_id.clone()),
            },
        )
        .expect("exact retained selector read for legacy base failed snapshot should succeed");
    assert_eq!(
        legacy_fup_selected.result_id.as_deref(),
        Some(legacy_fup_result_id.as_str()),
        "exact retained resultId must be preserved"
    );
    assert_eq!(
        legacy_fup_selected.result.findings_incomplete,
        Some(true),
        "legacy base failed follow-up snapshot must normalize findingsIncomplete to Some(true)"
    );
    assert_eq!(
        legacy_fup_selected.result.original_output_unavailable,
        Some(true),
        "legacy base failed follow-up snapshot must normalize originalOutputUnavailable to Some(true)"
    );
    assert!(
        !legacy_fup_selected
            .review_attempt_provenance
            .expect("provenance present")
            .raw_output_available,
        "legacy base failed follow-up snapshot must withhold stale attempt-1 rawOutput"
    );
    let legacy_fup_retained_out = legacy_fup_state
        .get_delegation_result_output_selected(
            &legacy_fup_parent,
            &legacy_fup_id,
            0,
            4096,
            &DelegationResultSelection {
                submission_attempt: Some(2),
                result_id: Some(legacy_fup_result_id),
            },
        )
        .expect_err("retained raw output read for legacy base failed follow-up must return 404");
    assert_eq!(legacy_fup_retained_out.status, StatusCode::NOT_FOUND);
    // Verify fan-in wording uses "legacy failed record" (never "legacy canceled record")
    // in both the Evidence line and the Findings incomplete bullet (R11 Low).
    legacy_fup_state
        .create_delegation_wait(
            &legacy_fup_parent,
            CreateDelegationWaitRequest {
                delegation_ids: vec![legacy_fup_id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Legacy failed follow-up fan-in".to_owned()),
            },
        )
        .expect("wait on legacy failed follow-up should fan in immediately");
    let legacy_fup_fan_in = find_fan_in_prompt(
        &legacy_fup_state,
        &legacy_fup_parent,
        "Legacy failed follow-up fan-in",
    );
    assert!(
        legacy_fup_fan_in.contains("legacy failed record"),
        "fan-in should identify legacy failed record: {legacy_fup_fan_in}"
    );
    assert!(
        !legacy_fup_fan_in.contains("legacy canceled record"),
        "fan-in for legacy failed follow-up must not call it a canceled record: {legacy_fup_fan_in}"
    );

    // Case 24b (R11 M2): An already-started legacy failed Reviewer follow-up
    // (`submissionAttempt == 2`, `findingsIncomplete == Some(true)` written by
    // base lifecycle settlement) must keep genuine attempt-2 prose readable on
    // BOTH default paging and exact retained selector reads.
    let (legacy_started_state, _, legacy_started_parent) = mailbox_test_state();
    let (legacy_started_id, legacy_started_child) =
        install_required_review_delegation(&legacy_started_state, &legacy_started_parent);
    let legacy_started_prose =
        "ATTEMPT-2-GENUINE-PROSE: High finding emitted by started legacy follow-up.";
    {
        let mut inner = legacy_started_state
            .inner
            .lock()
            .expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&legacy_started_child)
            .expect("child should exist");
        let msg_id = inner.next_message_id();
        push_message_on_record(
            &mut inner.sessions[child_index],
            Message::Text {
                attachments: Vec::new(),
                id: msg_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: legacy_started_prose.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        let index = inner
            .find_delegation_index(&legacy_started_id)
            .expect("delegation should exist");
        let record = &mut inner.delegations[index];
        record.review_result_submission_attempt = 2;
        record.status = DelegationStatus::Failed;
        record.completed_at = Some(stamp_now());
        record.review_result_schema_version = None;
        record.submitted_review_result = None;
        record.attempt.failed_output_message_id = None;
        record.attempt.failed_without_output = false;
        record.attempt.original_output_unavailable = false;
        record.result = Some(Box::new(DelegationResult {
            base_revision: None,
            worktree_path: None,
            worker_output_unavailable: None,
            original_output_unavailable: None,
            reviewer_mcp_observations: Vec::new(),
            delegation_id: legacy_started_id.clone(),
            child_session_id: legacy_started_child.clone(),
            status: DelegationStatus::Failed,
            summary: "child finished without a result packet".to_owned(),
            findings: Vec::new(),
            findings_incomplete: Some(true),
            changed_files: Vec::new(),
            observed_workspace_changes: Vec::new(),
            observed_workspace_changes_omitted: 0,
            files_inspected: Vec::new(),
            commands_run: Vec::new(),
            notes: Vec::new(),
        }));
    }
    let legacy_started_paged = legacy_started_state
        .get_delegation_result_output(&legacy_started_parent, &legacy_started_id, 0, 4096)
        .expect("default paging for started legacy failed follow-up must return attempt-2 prose");
    assert!(!legacy_started_paged.summary_fallback);
    assert_eq!(legacy_started_paged.output, legacy_started_prose);
    let (legacy_started_snap, _) = legacy_started_state
        .retain_review_attempt(&legacy_started_parent, &legacy_started_id, 2)
        .expect("initial retain should succeed");
    let legacy_started_slot_key = review_attempt_key(&legacy_started_id, 1);
    let legacy_started_slot_row = legacy_started_state
        .mailbox_store
        .read_idempotent_message(&legacy_started_child, &legacy_started_slot_key)
        .expect("slot read")
        .expect("slot exists");
    let legacy_started_key = legacy_started_state
        .mailbox_store
        .review_attempt_auth_key(false)
        .expect("auth key read")
        .expect("auth key exists");
    let mut legacy_started_slot: ReviewCustodySlot =
        decode_review_value(&legacy_started_slot_row.body, &legacy_started_key)
            .expect("slot decode");
    let mut legacy_started_val =
        serde_json::to_value(&legacy_started_snap).expect("serialize snapshot");
    let legacy_started_obj = legacy_started_val.as_object_mut().expect("snapshot object");
    legacy_started_obj.remove("confirmedNoOutput");
    legacy_started_obj.remove("structuredResultPromoted");
    let legacy_started_snap: ReviewAttemptSnapshot =
        serde_json::from_value(legacy_started_val).expect("reparse legacy started snapshot");
    let legacy_started_candidate: SignedReviewAttempt = serde_json::from_str(
        &encode_review_value(&legacy_started_snap, &legacy_started_key)
            .expect("sign legacy started snapshot"),
    )
    .expect("parse signed candidate");
    let legacy_started_result_id =
        review_candidate_id(&legacy_started_candidate).expect("compute resultId");
    legacy_started_slot.candidate = Some(legacy_started_candidate);
    if let Some(publication) = legacy_started_slot.publication.as_mut() {
        publication.result_id = legacy_started_result_id.clone();
    }
    let legacy_started_slot_body =
        encode_review_value(&legacy_started_slot, &legacy_started_key).expect("encode slot");
    legacy_started_state
        .mailbox_store
        .connection()
        .expect("sqlite connection")
        .execute(
            "UPDATE mailbox_messages SET body=?2 WHERE id=?1",
            rusqlite::params![legacy_started_slot_row.message_id, legacy_started_slot_body],
        )
        .expect("slot update");
    let legacy_started_selected = legacy_started_state
        .get_delegation_result_selected(
            &legacy_started_parent,
            &legacy_started_id,
            &DelegationResultSelection {
                submission_attempt: Some(2),
                result_id: Some(legacy_started_result_id.clone()),
            },
        )
        .expect("exact retained selector for started legacy failed follow-up must succeed");
    assert!(
        legacy_started_selected
            .review_attempt_provenance
            .expect("provenance present")
            .raw_output_available,
        "started legacy failed follow-up must preserve rawOutputAvailable=true"
    );
    let legacy_started_retained_out = legacy_started_state
        .get_delegation_result_output_selected(
            &legacy_started_parent,
            &legacy_started_id,
            0,
            4096,
            &DelegationResultSelection {
                submission_attempt: Some(2),
                result_id: Some(legacy_started_result_id),
            },
        )
        .expect(
            "exact retained output for started legacy failed follow-up must return attempt-2 prose",
        );
    assert!(!legacy_started_retained_out.summary_fallback);
    assert_eq!(legacy_started_retained_out.output, legacy_started_prose);

    // Case 25 (R12 M1): Recovering and promoting a durable attempt-2 envelope
    // onto a legacy base-persisted unstarted failed Reviewer follow-up must
    // persist the legacy summary-only fence (`original_output_unavailable = true`)
    // before reopening Failed, so post-promotion paging returns summaryFallback=true
    // and exact retained compact/output reads never expose attempt 1 prose.
    let (legacy_rec_fail_state, _, legacy_rec_fail_parent) = mailbox_test_state();
    let (legacy_rec_fail_id, legacy_rec_fail_child) =
        install_required_review_delegation(&legacy_rec_fail_state, &legacy_rec_fail_parent);
    let legacy_rec_attempt1_prose =
        "LEGACY-REC-ATTEMPT-1: must never leak after reopening and promoting legacy Failed.";
    {
        let mut inner = legacy_rec_fail_state
            .inner
            .lock()
            .expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&legacy_rec_fail_child)
            .expect("child should exist");
        let msg_id = inner.next_message_id();
        push_message_on_record(
            &mut inner.sessions[child_index],
            Message::Text {
                attachments: Vec::new(),
                id: msg_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: legacy_rec_attempt1_prose.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        let index = inner
            .find_delegation_index(&legacy_rec_fail_id)
            .expect("delegation should exist");
        let record = &mut inner.delegations[index];
        record.review_result_submission_attempt = 2;
        record.status = DelegationStatus::Failed;
        record.completed_at = Some(stamp_now());
        record.review_result_schema_version = None;
        record.submitted_review_result = None;
        record.attempt.failed_output_message_id = None;
        record.attempt.failed_without_output = false;
        record.attempt.original_output_unavailable = false;
        record.result = Some(Box::new(DelegationResult {
            base_revision: None,
            worktree_path: None,
            worker_output_unavailable: None,
            original_output_unavailable: None,
            reviewer_mcp_observations: Vec::new(),
            delegation_id: legacy_rec_fail_id.clone(),
            child_session_id: legacy_rec_fail_child.clone(),
            status: DelegationStatus::Failed,
            summary: "runtime spawn disabled in base build".to_owned(),
            findings: Vec::new(),
            findings_incomplete: Some(false),
            changed_files: Vec::new(),
            observed_workspace_changes: Vec::new(),
            observed_workspace_changes_omitted: 0,
            files_inspected: Vec::new(),
            commands_run: Vec::new(),
            notes: Vec::new(),
        }));
    }
    let legacy_rec_env_body = serde_json::to_string(&DelegationReviewMailboxResult {
        schema_version: DELEGATION_REVIEW_RESULT_SCHEMA_VERSION,
        kind: DELEGATION_REVIEW_RESULT_KIND.to_owned(),
        delegation_id: legacy_rec_fail_id.clone(),
        child_session_id: legacy_rec_fail_child.clone(),
        submission_attempt: 2,
        status: DelegationStatus::Completed,
        summary: "Promoted attempt-2 High finding from legacy failed record.".to_owned(),
        findings: vec![DelegationFinding {
            severity: "High".to_owned(),
            file: Some("src/delegation_review_results.rs".to_owned()),
            line: Some(718),
            message: "Recovered High finding must keep legacy transcript fence.".to_owned(),
        }],
        files_inspected: vec!["src/delegation_review_results.rs".to_owned()],
        commands_run: Vec::new(),
        notes: Vec::new(),
        suggested_tracker_updates: Vec::new(),
    })
    .expect("serialize envelope");
    legacy_rec_fail_state
        .mailbox_store
        .append_delegation_review_result(&MailboxAppendInput {
            sender_session_id: legacy_rec_fail_child.clone(),
            sender_name: "Reviewer".to_owned(),
            target_session_id: legacy_rec_fail_parent.clone(),
            target_name: "Parent".to_owned(),
            topic: Some(DELEGATION_REVIEW_RESULT_TOPIC.to_owned()),
            state_stamp: Some(format!("{legacy_rec_fail_id}:2")),
            body: legacy_rec_env_body,
            idempotency_key: delegation_review_result_idempotency_key(&legacy_rec_fail_id, 2),
        })
        .expect("append durable envelope");
    let legacy_rec_compact = legacy_rec_fail_state
        .get_delegation_result(&legacy_rec_fail_parent, &legacy_rec_fail_id)
        .expect("compact read should reopen and promote durable attempt-2 envelope");
    assert_eq!(
        legacy_rec_compact.result.status,
        DelegationStatus::Completed
    );
    assert_eq!(legacy_rec_compact.result.findings.len(), 1);
    assert_eq!(
        legacy_rec_compact.result.original_output_unavailable,
        Some(true),
        "reopening legacy Failed to promote envelope must preserve originalOutputUnavailable=true"
    );
    let legacy_rec_paged = legacy_rec_fail_state
        .get_delegation_result_output(&legacy_rec_fail_parent, &legacy_rec_fail_id, 0, 4096)
        .expect("default paging after promoting legacy Failed must return summary fallback");
    assert!(legacy_rec_paged.summary_fallback);
    assert_eq!(
        legacy_rec_paged.output,
        "Promoted attempt-2 High finding from legacy failed record."
    );
    let (legacy_rec_snap, legacy_rec_result_id) = legacy_rec_fail_state
        .retain_review_attempt(&legacy_rec_fail_parent, &legacy_rec_fail_id, 2)
        .expect("retain promoted attempt 2 should succeed");
    assert!(legacy_rec_snap.raw_output.is_none());
    let legacy_rec_selected = legacy_rec_fail_state
        .get_delegation_result_selected(
            &legacy_rec_fail_parent,
            &legacy_rec_fail_id,
            &DelegationResultSelection {
                submission_attempt: Some(2),
                result_id: Some(legacy_rec_result_id.clone()),
            },
        )
        .expect("exact retained compact read should succeed");
    assert_eq!(
        legacy_rec_selected.result.original_output_unavailable,
        Some(true)
    );
    assert!(
        !legacy_rec_selected
            .review_attempt_provenance
            .expect("provenance")
            .raw_output_available
    );
    let legacy_rec_out_err = legacy_rec_fail_state
        .get_delegation_result_output_selected(
            &legacy_rec_fail_parent,
            &legacy_rec_fail_id,
            0,
            4096,
            &DelegationResultSelection {
                submission_attempt: Some(2),
                result_id: Some(legacy_rec_result_id),
            },
        )
        .expect_err("retained raw output read must return 404");
    assert_eq!(legacy_rec_out_err.status, StatusCode::NOT_FOUND);

    // Case 26 (R13 M1): Direct promotion of an already-recorded provisional
    // `submitted_review_result` during a before-start queued follow-up failure
    // must carry `attempt.original_output_unavailable = true` through
    // `terminalize_submitted_review_result_locked`, so default paging returns
    // `summaryFallback=true`, compact/retained reads report
    // `originalOutputUnavailable=true`, and retention never captures attempt-1 prose.
    let (direct_promo_state, _, direct_promo_parent) = mailbox_test_state();
    let (direct_promo_id, direct_promo_child) =
        install_required_review_delegation(&direct_promo_state, &direct_promo_parent);
    direct_promo_state
        .submit_delegation_review_result(
            &direct_promo_child,
            SubmitDelegationReviewResultRequest {
                schema_version: DELEGATION_REVIEW_RESULT_SCHEMA_VERSION,
                status: DelegationStatus::Completed,
                summary: "Attempt 1 done.".to_owned(),
                findings: Vec::new(),
                files_inspected: vec!["src/delegations.rs".to_owned()],
                commands_run: Vec::new(),
                notes: Vec::new(),
                suggested_tracker_updates: Vec::new(),
            },
        )
        .expect("attempt 1 structured submission should succeed");
    let direct_promo_attempt1_prose =
        "DIRECT-PROMO-ATTEMPT-1: must never leak through before-start provisional promotion.";
    finish_delegation_child_with_assistant_text(
        &direct_promo_state,
        &direct_promo_child,
        direct_promo_attempt1_prose,
    );
    direct_promo_state
        .refresh_delegation_for_child_session(&direct_promo_child)
        .expect("attempt 1 refresh should succeed");
    let direct_promo_project = {
        let mut inner = direct_promo_state
            .inner
            .lock()
            .expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&direct_promo_child)
            .expect("child should exist");
        let root = direct_promo_state
            .test_temp_root
            .as_ref()
            .expect("temp root")
            .path()
            .to_string_lossy()
            .into_owned();
        let project = inner
            .create_project(
                Some("Direct promo before-start reset".to_owned()),
                root,
                default_local_remote_id(),
            )
            .id;
        inner
            .session_mut_by_index(child_index)
            .expect("child should be mutable")
            .session
            .project_id = Some(project.clone());
        assert!(inner.engram_project_resets.claim(&project).is_some());
        let parent_index = inner
            .find_session_index(&direct_promo_parent)
            .expect("parent should exist");
        inner.sessions[parent_index].session.status = SessionStatus::Active;
        project
    };
    direct_promo_state
        .followup_delegation(
            &direct_promo_parent,
            &direct_promo_id,
            "Attempt 2 queued follow-up with base-recorded provisional result.".to_owned(),
        )
        .expect("attempt 2 should queue behind project reset");
    // Simulate base build having already recorded `submitted_review_result`
    // while attempt 2 was still queued before upgrading.
    {
        let mut inner = direct_promo_state
            .inner
            .lock()
            .expect("state mutex poisoned");
        let index = inner
            .find_delegation_index(&direct_promo_id)
            .expect("delegation should exist");
        inner.delegations[index].submitted_review_result = Some(Box::new(DelegationResult {
            base_revision: None,
            worktree_path: None,
            worker_output_unavailable: None,
            original_output_unavailable: None,
            reviewer_mcp_observations: Vec::new(),
            delegation_id: direct_promo_id.clone(),
            child_session_id: direct_promo_child.clone(),
            status: DelegationStatus::Completed,
            summary: "Directly promoted attempt-2 provisional result.".to_owned(),
            findings: vec![DelegationFinding {
                severity: "High".to_owned(),
                file: Some("src/delegations.rs".to_owned()),
                line: Some(5458),
                message: "Direct promotion must keep transcript fence.".to_owned(),
            }],
            findings_incomplete: Some(false),
            changed_files: Vec::new(),
            observed_workspace_changes: Vec::new(),
            observed_workspace_changes_omitted: 0,
            files_inspected: vec!["src/delegations.rs".to_owned()],
            commands_run: Vec::new(),
            notes: Vec::new(),
        }));
        let generation = inner
            .engram_project_resets
            .owners
            .get(&direct_promo_project)
            .copied()
            .expect("reset generation should exist");
        assert!(
            inner
                .engram_project_resets
                .release(&direct_promo_project, generation)
        );
    }
    let direct_promo_err = direct_promo_state
        .start_next_queued_turn_off_lock(&direct_promo_child, true, false)
        .err()
        .expect("delayed runtime start must fail");
    assert!(
        format!("{direct_promo_err:#}").contains("spawn"),
        "{direct_promo_err:#}"
    );
    let direct_promo_compact = direct_promo_state
        .get_delegation_result(&direct_promo_parent, &direct_promo_id)
        .expect("compact read should succeed");
    assert_eq!(
        direct_promo_compact.result.status,
        DelegationStatus::Completed
    );
    assert_eq!(direct_promo_compact.result.findings.len(), 1);
    assert_eq!(
        direct_promo_compact.result.original_output_unavailable,
        Some(true),
        "direct provisional promotion during before-start failure must set originalOutputUnavailable=true"
    );
    let direct_promo_paged = direct_promo_state
        .get_delegation_result_output(&direct_promo_parent, &direct_promo_id, 0, 4096)
        .expect("default paging must return summary fallback instead of attempt 1 prose");
    assert!(direct_promo_paged.summary_fallback);
    assert_eq!(
        direct_promo_paged.output,
        "Directly promoted attempt-2 provisional result."
    );
    let (direct_promo_snap, direct_promo_result_id) = direct_promo_state
        .retain_review_attempt(&direct_promo_parent, &direct_promo_id, 2)
        .expect("retain promoted attempt 2 should succeed");
    assert!(direct_promo_snap.raw_output.is_none());
    let direct_promo_selected = direct_promo_state
        .get_delegation_result_selected(
            &direct_promo_parent,
            &direct_promo_id,
            &DelegationResultSelection {
                submission_attempt: Some(2),
                result_id: Some(direct_promo_result_id.clone()),
            },
        )
        .expect("exact retained compact read should succeed");
    assert_eq!(
        direct_promo_selected.result.original_output_unavailable,
        Some(true)
    );
    let direct_promo_out_err = direct_promo_state
        .get_delegation_result_output_selected(
            &direct_promo_parent,
            &direct_promo_id,
            0,
            4096,
            &DelegationResultSelection {
                submission_attempt: Some(2),
                result_id: Some(direct_promo_result_id),
            },
        )
        .expect_err("retained raw output read must return 404");
    assert_eq!(direct_promo_out_err.status, StatusCode::NOT_FOUND);

    let _ = fs::remove_file(state.persistence_path.as_path());
    let _ = fs::remove_file(masked_state.persistence_path.as_path());
    let _ = fs::remove_file(removed_state.persistence_path.as_path());
    let _ = fs::remove_file(prov_state.persistence_path.as_path());
    let _ = fs::remove_file(quiet_state.persistence_path.as_path());
    let _ = fs::remove_file(race_state.persistence_path.as_path());
    let _ = fs::remove_file(late_state.persistence_path.as_path());
    let _ = fs::remove_file(legacy_state.persistence_path.as_path());
    let _ = fs::remove_file(budget_state.persistence_path.as_path());
    let _ = fs::remove_file(followup_state.persistence_path.as_path());
    let _ = fs::remove_file(err_cancel_state.persistence_path.as_path());
    let _ = fs::remove_file(err_promote_state.persistence_path.as_path());
    let _ = fs::remove_file(legacy_failed_state.persistence_path.as_path());
    let _ = fs::remove_file(cold_state.persistence_path.as_path());
    let _ = fs::remove_file(queued_state.persistence_path.as_path());
    let _ = fs::remove_file(unpromoted_state.persistence_path.as_path());
    let _ = fs::remove_file(qremove_state.persistence_path.as_path());
    let _ = fs::remove_file(stale_start_state.persistence_path.as_path());
    let _ = fs::remove_file(prepared_state.persistence_path.as_path());
    let _ = fs::remove_file(legacy_prov_state.persistence_path.as_path());
    let _ = fs::remove_file(failed_send_state.persistence_path.as_path());
    let _ = fs::remove_file(unstarted_rec_state.persistence_path.as_path());
    let _ = fs::remove_file(direct_rec_state.persistence_path.as_path());
    let _ = fs::remove_file(unstarted_fail_state.persistence_path.as_path());
    let _ = fs::remove_file(dur_fail_state.persistence_path.as_path());
    let _ = fs::remove_file(legacy_fup_state.persistence_path.as_path());
    let _ = fs::remove_file(legacy_started_state.persistence_path.as_path());
    let _ = fs::remove_file(legacy_rec_fail_state.persistence_path.as_path());
    let _ = fs::remove_file(direct_promo_state.persistence_path.as_path());
}

#[test]
fn idle_unstructured_reviewer_preserves_completed_packet_before_trailing_update() {
    let find_fan_in_prompt = |state: &AppState, parent_id: &str, title: &str| -> String {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let parent = inner
            .sessions
            .iter()
            .find(|record| record.session.id == parent_id)
            .expect("parent session should exist");
        parent
            .session
            .messages
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::Text {
                    author: Author::You,
                    text,
                    ..
                } if text.contains(title) => Some(text.clone()),
                _ => None,
            })
            .or_else(|| {
                parent
                    .queued_prompts
                    .iter()
                    .rev()
                    .map(|queued| queued.pending_prompt.text.clone())
                    .find(|text| text.contains(title))
            })
            .unwrap_or_else(|| panic!("parent should receive fan-in prompt `{title}`"))
    };

    // Case 1: Idle unstructured Reviewer emits a Completed result packet with a
    // High finding followed by a trailing plain assistant update in the same
    // turn. Settlement downgrades the missing structured review to Failed, must
    // pin the packet's message ID, and both paged full-output reads and
    // retained-attempt capture must return the High-bearing packet rather than
    // the trailing plain update.
    let (state, parent_id, _) = mailbox_test_state();
    install_delegation_codex_runtime(&state, "idle-unstructured-reviewer-trailing");
    let created = state
        .create_read_only_delegation(
            &parent_id,
            CreateDelegationRequest {
                prompt: "Review completed packet with trailing update.".to_owned(),
                title: Some("Idle unstructured reviewer with trailing update".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("reviewer delegation should be created");
    state
        .create_delegation_wait(
            &parent_id,
            CreateDelegationWaitRequest {
                delegation_ids: vec![created.delegation.id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Trailing update reviewer fan-in".to_owned()),
            },
        )
        .expect("wait should be scheduled");

    let high_packet = "## Result\n\nStatus: completed\n\n### Summary:\nFound one High defect before trailing update.\n\n### Findings:\n- **High — `src/lib.rs:99`:** Pinned original packet must survive trailing plain update.\n\n### Changed files:\n- None";
    let trailing_update = "Finished writing review summary above.";
    let packet_msg_id = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&created.delegation.child_session_id)
            .expect("child session should exist");
        let packet_id = inner.next_message_id();
        let trailing_id = inner.next_message_id();
        let child = inner
            .session_mut_by_index(child_index)
            .expect("child session should be mutable");
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: packet_id.clone(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: high_packet.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: trailing_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: trailing_update.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        child.session.status = SessionStatus::Idle;
        packet_id
    };

    state
        .refresh_delegation_for_child_session(&created.delegation.child_session_id)
        .expect("idle unstructured reviewer should settle");

    let compact = state
        .get_delegation_result(&parent_id, &created.delegation.id)
        .expect("compact result should be readable");
    assert_eq!(compact.result.status, DelegationStatus::Failed);
    assert_eq!(compact.result.findings_incomplete, Some(true));
    assert_eq!(compact.result.original_output_unavailable, None);
    {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let record = inner
            .delegations
            .iter()
            .find(|record| record.id == created.delegation.id)
            .expect("delegation record should exist");
        assert_eq!(
            record.attempt.failed_output_message_id.as_deref(),
            Some(packet_msg_id.as_str()),
            "downgraded unstructured reviewer must pin the selected Completed packet message ID"
        );
    }

    let raw = state
        .get_delegation_result_output(&parent_id, &created.delegation.id, 0, 4096)
        .expect("paged original output should return the High-bearing packet");
    assert!(!raw.summary_fallback);
    assert!(
        raw.output.contains("High — `src/lib.rs:99`"),
        "paged output must return the pinned High packet, got: {}",
        raw.output
    );
    assert!(
        !raw.output.contains(trailing_update),
        "paged output must not return the trailing plain update"
    );

    let (retained_snap, retained_result_id) = state
        .retain_review_attempt(&parent_id, &created.delegation.id, 1)
        .expect("retain review attempt 1 should succeed");
    assert!(
        retained_snap
            .raw_output
            .as_deref()
            .is_some_and(|raw| raw.contains("High — `src/lib.rs:99`")),
        "retained attempt raw output must capture the pinned High packet, got: {:?}",
        retained_snap.raw_output
    );
    let retained_raw = state
        .get_delegation_result_output_selected(
            &parent_id,
            &created.delegation.id,
            0,
            4096,
            &DelegationResultSelection {
                submission_attempt: Some(1),
                result_id: Some(retained_result_id),
            },
        )
        .expect("retained attempt paged output should succeed");
    assert!(!retained_raw.summary_fallback);
    assert!(retained_raw.output.contains("High — `src/lib.rs:99`"));

    let fan_in = find_fan_in_prompt(&state, &parent_id, "Trailing update reviewer fan-in");
    assert!(
        !fan_in.contains("Findings:\n- None"),
        "fan-in must not report Findings: None, got:\n{fan_in}"
    );
    assert!(
        fan_in.contains("outputOffset"),
        "fan-in should direct reader to exact original paging, got:\n{fan_in}"
    );

    // Case 2: If the pinned packet message is evicted from the sliding window
    // while the trailing plain update remains in memory, full-output paging
    // must not fall through to the trailing plain update as summaryFallback=false;
    // it must disclose originalOutputUnavailable=true and return summaryFallback=true.
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&created.delegation.child_session_id)
            .expect("child session should exist");
        for index in 0..SESSION_IN_MEMORY_MESSAGE_LIMIT {
            let cmd_id = inner.next_message_id();
            let child = inner
                .session_mut_by_index(child_index)
                .expect("child session should be mutable");
            push_message_on_record(
                child,
                Message::Command {
                    id: cmd_id,
                    timestamp: stamp_now(),
                    author: Author::Assistant,
                    command: format!("rg filler-{index}"),
                    command_language: Some("shell".to_owned()),
                    output: String::new(),
                    output_language: Some("text".to_owned()),
                    status: CommandStatus::Success,
                },
            );
        }
        let trailing_after_eviction_id = inner.next_message_id();
        let child = inner
            .session_mut_by_index(child_index)
            .expect("child session should be mutable");
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: trailing_after_eviction_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: trailing_update.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        trim_retained_session_messages(
            &mut inner.sessions[child_index],
            SESSION_IN_MEMORY_MESSAGE_LIMIT,
        );
        assert!(inner.sessions[child_index].message_start_index > 0);
        assert!(
            inner.sessions[child_index]
                .session
                .messages
                .iter()
                .all(|message| message.id() != packet_msg_id)
        );
    }
    let evicted_compact = state
        .get_delegation_result(&parent_id, &created.delegation.id)
        .expect("compact result should remain readable after pinned packet eviction");
    assert_eq!(evicted_compact.result.findings_incomplete, Some(true));
    assert_eq!(
        evicted_compact.result.original_output_unavailable,
        Some(true)
    );
    let evicted_raw = state
        .get_delegation_result_output(&parent_id, &created.delegation.id, 0, 4096)
        .expect("paged output after pinned packet eviction should return summary fallback");
    assert!(
        evicted_raw.summary_fallback,
        "evicted pinned packet must return summaryFallback=true instead of trailing plain update: {}",
        evicted_raw.output
    );
    assert!(!evicted_raw.output.contains(trailing_update));

    // Case 3: Errored unstructured Reviewer whose latest assistant message is a
    // Completed High-bearing packet also pins its message ID so a late
    // post-settlement assistant chunk cannot hijack full-output paging.
    let err_state = test_app_state();
    install_delegation_codex_runtime(&err_state, "errored-unstructured-reviewer-late-chunk");
    let err_parent = test_session_id(&err_state, Agent::Codex);
    let err_created = err_state
        .create_read_only_delegation(
            &err_parent,
            CreateDelegationRequest {
                prompt: "Review errored packet with late chunk.".to_owned(),
                title: Some("Errored unstructured reviewer".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("errored reviewer delegation should be created");
    let err_packet_id = {
        let mut inner = err_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&err_created.delegation.child_session_id)
            .expect("child session should exist");
        let packet_id = inner.next_message_id();
        let child = inner
            .session_mut_by_index(child_index)
            .expect("child session should be mutable");
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: packet_id.clone(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: high_packet.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        child.session.status = SessionStatus::Error;
        packet_id
    };
    err_state
        .refresh_delegation_for_child_session(&err_created.delegation.child_session_id)
        .expect("errored unstructured reviewer should settle");
    {
        let mut inner = err_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&err_created.delegation.child_session_id)
            .expect("child session should exist");
        let late_id = inner.next_message_id();
        let child = inner
            .session_mut_by_index(child_index)
            .expect("child session should be mutable");
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: late_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: "Late transport error chunk after settlement.".to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        let record = inner
            .delegations
            .iter()
            .find(|record| record.id == err_created.delegation.id)
            .expect("errored delegation record should exist");
        assert_eq!(
            record.attempt.failed_output_message_id.as_deref(),
            Some(err_packet_id.as_str())
        );
    }
    let err_raw = err_state
        .get_delegation_result_output(&err_parent, &err_created.delegation.id, 0, 4096)
        .expect("errored reviewer paged output should return pinned packet");
    assert!(!err_raw.summary_fallback);
    assert!(err_raw.output.contains("High — `src/lib.rs:99`"));

    let _ = fs::remove_file(state.persistence_path.as_path());
    let _ = fs::remove_file(err_state.persistence_path.as_path());
}

#[test]
fn error_child_with_current_turn_finding_packet_and_trailing_error_pins_packet_while_preserving_error_summary()
 {
    let high_packet = "## Result\n\nStatus: completed\n\n### Summary:\nFound one High defect before runtime error.\n\n### Findings:\n- **High — `src/lib.rs:120`:** Current-turn High packet must remain retrievable after trailing error.\n\n### Changed files:\n- None";
    let clean_packet = "## Result\n\nStatus: completed\n\n### Summary:\nNo issues found after correction.\n\n### Findings:\n- None\n\n### Changed files:\n- None";
    let error_text = "Runtime crashed before emitting a final packet.";

    // Case 1: Explorer in SessionStatus::Error with an earlier current-turn
    // High-bearing packet and trailing plain error text preserves Failed and
    // the terminal error summary while pinning the High-bearing packet for
    // full-output paging, and fails closed if that pinned packet is evicted.
    let exp_state = test_app_state();
    let exp_parent = test_session_id(&exp_state, Agent::Codex);
    let exp_created = exp_state
        .create_read_only_delegation(
            &exp_parent,
            CreateDelegationRequest {
                prompt: "Explore and report findings.".to_owned(),
                title: Some("Explorer error with High packet".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("explorer delegation should be created");
    let exp_packet_id = {
        let mut inner = exp_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&exp_created.delegation.child_session_id)
            .expect("child session should exist");
        let packet_id = inner.next_message_id();
        let error_id = inner.next_message_id();
        let child = inner
            .session_mut_by_index(child_index)
            .expect("child session should be mutable");
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: packet_id.clone(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: high_packet.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: error_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: error_text.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        child.session.status = SessionStatus::Error;
        child.session.preview = "simulated explorer runtime error".to_owned();
        packet_id
    };
    exp_state
        .refresh_delegation_for_child_session(&exp_created.delegation.child_session_id)
        .expect("errored explorer should settle");
    let exp_compact = exp_state
        .get_delegation_result(&exp_parent, &exp_created.delegation.id)
        .expect("compact result should be readable");
    assert_eq!(exp_compact.result.status, DelegationStatus::Failed);
    assert_eq!(
        exp_compact.result.summary,
        "simulated explorer runtime error"
    );
    assert_eq!(exp_compact.result.findings_incomplete, Some(true));
    assert_eq!(exp_compact.result.original_output_unavailable, None);
    let exp_raw = exp_state
        .get_delegation_result_output(&exp_parent, &exp_created.delegation.id, 0, 4096)
        .expect("paged output should return pinned High packet");
    assert!(!exp_raw.summary_fallback);
    assert_eq!(
        exp_raw.output, high_packet,
        "Explorer Error with current-turn High packet and trailing error text must page the pinned High packet"
    );

    // Evicting the pinned packet while trailing error text stays in memory must
    // disclose originalOutputUnavailable=true and return summaryFallback=true.
    {
        let mut inner = exp_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&exp_created.delegation.child_session_id)
            .expect("child session should exist");
        for index in 0..SESSION_IN_MEMORY_MESSAGE_LIMIT {
            let cmd_id = inner.next_message_id();
            let child = inner
                .session_mut_by_index(child_index)
                .expect("child session should be mutable");
            push_message_on_record(
                child,
                Message::Command {
                    id: cmd_id,
                    timestamp: stamp_now(),
                    author: Author::Assistant,
                    command: format!("rg exp-filler-{index}"),
                    command_language: Some("shell".to_owned()),
                    output: String::new(),
                    output_language: Some("text".to_owned()),
                    status: CommandStatus::Success,
                },
            );
        }
        let trailing_id = inner.next_message_id();
        let child = inner
            .session_mut_by_index(child_index)
            .expect("child session should be mutable");
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: trailing_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: error_text.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        trim_retained_session_messages(
            &mut inner.sessions[child_index],
            SESSION_IN_MEMORY_MESSAGE_LIMIT,
        );
        assert!(
            inner.sessions[child_index]
                .session
                .messages
                .iter()
                .all(|message| message.id() != exp_packet_id)
        );
    }
    let exp_evicted = exp_state
        .get_delegation_result(&exp_parent, &exp_created.delegation.id)
        .expect("compact result should remain readable after eviction");
    assert_eq!(exp_evicted.result.original_output_unavailable, Some(true));
    let exp_evicted_raw = exp_state
        .get_delegation_result_output(&exp_parent, &exp_created.delegation.id, 0, 4096)
        .expect("evicted pinned packet should return summary fallback");
    assert!(exp_evicted_raw.summary_fallback);
    assert_eq!(exp_evicted_raw.output, "simulated explorer runtime error");

    // Case 2: Reviewer in SessionStatus::Error with current-turn High-bearing
    // Completed packet + trailing plain update preserves Failed and error
    // summary while pinning the High packet for both paging and retained capture.
    let (rev_state, rev_parent, _) = mailbox_test_state();
    install_delegation_codex_runtime(&rev_state, "reviewer-error-high-trailing");
    let rev_created = rev_state
        .create_read_only_delegation(
            &rev_parent,
            CreateDelegationRequest {
                prompt: "Review and report findings.".to_owned(),
                title: Some("Reviewer error with High packet".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("reviewer delegation should be created");
    let rev_packet_id = {
        let mut inner = rev_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&rev_created.delegation.child_session_id)
            .expect("child session should exist");
        let packet_id = inner.next_message_id();
        let trailing_id = inner.next_message_id();
        let child = inner
            .session_mut_by_index(child_index)
            .expect("child session should be mutable");
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: packet_id.clone(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: high_packet.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: trailing_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: "Finished writing review summary above.".to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        child.session.status = SessionStatus::Error;
        child.session.preview = "reviewer runtime disconnected".to_owned();
        packet_id
    };
    rev_state
        .refresh_delegation_for_child_session(&rev_created.delegation.child_session_id)
        .expect("errored reviewer should settle");
    let rev_compact = rev_state
        .get_delegation_result(&rev_parent, &rev_created.delegation.id)
        .expect("reviewer compact result should be readable");
    assert_eq!(rev_compact.result.status, DelegationStatus::Failed);
    assert_eq!(rev_compact.result.summary, "reviewer runtime disconnected");
    assert_eq!(rev_compact.result.findings_incomplete, Some(true));
    assert_eq!(rev_compact.result.original_output_unavailable, None);
    {
        let inner = rev_state.inner.lock().expect("state mutex poisoned");
        let record = inner
            .delegations
            .iter()
            .find(|record| record.id == rev_created.delegation.id)
            .expect("reviewer delegation record should exist");
        assert_eq!(
            record.attempt.failed_output_message_id.as_deref(),
            Some(rev_packet_id.as_str())
        );
    }
    let rev_raw = rev_state
        .get_delegation_result_output(&rev_parent, &rev_created.delegation.id, 0, 4096)
        .expect("reviewer paged output should return pinned High packet");
    assert!(!rev_raw.summary_fallback);
    assert_eq!(rev_raw.output, high_packet);
    let (rev_snap, rev_result_id) = rev_state
        .retain_review_attempt(&rev_parent, &rev_created.delegation.id, 1)
        .expect("retain review attempt 1 should succeed");
    assert_eq!(rev_snap.raw_output.as_deref(), Some(high_packet));
    let rev_selected_raw = rev_state
        .get_delegation_result_output_selected(
            &rev_parent,
            &rev_created.delegation.id,
            0,
            4096,
            &DelegationResultSelection {
                submission_attempt: Some(1),
                result_id: Some(rev_result_id),
            },
        )
        .expect("retained attempt paged output should return High packet");
    assert!(!rev_selected_raw.summary_fallback);
    assert_eq!(rev_selected_raw.output, high_packet);

    // Case 3 (Control A): Clean 0-finding packet followed by trailing error
    // text in SessionStatus::Error must NOT pin the clean packet; it keeps
    // Failed, the terminal error summary, and latest error text for paging.
    let clean_state = test_app_state();
    let clean_parent = test_session_id(&clean_state, Agent::Codex);
    let clean_created = clean_state
        .create_read_only_delegation(
            &clean_parent,
            CreateDelegationRequest {
                prompt: "Explore clean then error.".to_owned(),
                title: Some("Explorer error after clean packet".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("clean control delegation should be created");
    {
        let mut inner = clean_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&clean_created.delegation.child_session_id)
            .expect("child session should exist");
        let pkt_id = inner.next_message_id();
        let err_id = inner.next_message_id();
        let child = inner
            .session_mut_by_index(child_index)
            .expect("child session should be mutable");
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: pkt_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: clean_packet.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: err_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: error_text.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        child.session.status = SessionStatus::Error;
        child.session.preview = "clean packet then runtime error".to_owned();
    }
    clean_state
        .refresh_delegation_for_child_session(&clean_created.delegation.child_session_id)
        .expect("clean control should settle");
    let clean_compact = clean_state
        .get_delegation_result(&clean_parent, &clean_created.delegation.id)
        .expect("clean control compact result should be readable");
    assert_eq!(clean_compact.result.status, DelegationStatus::Failed);
    assert_eq!(
        clean_compact.result.summary,
        "clean packet then runtime error"
    );
    assert_eq!(clean_compact.result.findings_incomplete, Some(true));
    let clean_raw = clean_state
        .get_delegation_result_output(&clean_parent, &clean_created.delegation.id, 0, 4096)
        .expect("clean control paged output should return latest error text");
    assert!(!clean_raw.summary_fallback);
    assert_eq!(clean_raw.output, error_text);

    // Case 4 (Control B): High-bearing packet superseded within the same turn
    // by an explicit clean corrected packet, followed by trailing error text
    // in SessionStatus::Error, stops at the newest parseable packet (clean) and
    // must NOT resurrect the superseded High packet.
    let corrected_state = test_app_state();
    let corrected_parent = test_session_id(&corrected_state, Agent::Codex);
    let corrected_created = corrected_state
        .create_read_only_delegation(
            &corrected_parent,
            CreateDelegationRequest {
                prompt: "Explore High then corrected clean then error.".to_owned(),
                title: Some("Explorer error after corrected clean packet".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("corrected control delegation should be created");
    {
        let mut inner = corrected_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&corrected_created.delegation.child_session_id)
            .expect("child session should exist");
        let high_id = inner.next_message_id();
        let clean_id = inner.next_message_id();
        let err_id = inner.next_message_id();
        let child = inner
            .session_mut_by_index(child_index)
            .expect("child session should be mutable");
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: high_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: high_packet.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: clean_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: clean_packet.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: err_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: error_text.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        child.session.status = SessionStatus::Error;
        child.session.preview = "corrected clean then runtime error".to_owned();
    }
    corrected_state
        .refresh_delegation_for_child_session(&corrected_created.delegation.child_session_id)
        .expect("corrected control should settle");
    let corrected_compact = corrected_state
        .get_delegation_result(&corrected_parent, &corrected_created.delegation.id)
        .expect("corrected control compact result should be readable");
    assert_eq!(corrected_compact.result.status, DelegationStatus::Failed);
    assert_eq!(
        corrected_compact.result.summary,
        "corrected clean then runtime error"
    );
    let corrected_raw = corrected_state
        .get_delegation_result_output(&corrected_parent, &corrected_created.delegation.id, 0, 4096)
        .expect("corrected control paged output should return latest error text");
    assert!(!corrected_raw.summary_fallback);
    assert_eq!(corrected_raw.output, error_text);

    // Case 5 (Control C): Multi-turn follow-up isolation — an attempt-1 High
    // packet separated by an attempt-2 user prompt must NEVER be pinned when
    // attempt 2 fails in SessionStatus::Error with plain error text.
    let fup_state = test_app_state();
    let fup_parent = test_session_id(&fup_state, Agent::Codex);
    let fup_created = fup_state
        .create_read_only_delegation(
            &fup_parent,
            CreateDelegationRequest {
                prompt: "Attempt 1 explore.".to_owned(),
                title: Some("Follow-up turn error isolation".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Explorer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("follow-up isolation delegation should be created");
    let attempt2_error_text = "Attempt 2 crashed before any attempt-2 result packet.";
    {
        let mut inner = fup_state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&fup_created.delegation.child_session_id)
            .expect("child session should exist");
        let a1_id = inner.next_message_id();
        let a2_prompt_id = inner.next_message_id();
        let a2_err_id = inner.next_message_id();
        let child = inner
            .session_mut_by_index(child_index)
            .expect("child session should be mutable");
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: a1_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: high_packet.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: a2_prompt_id,
                timestamp: stamp_now(),
                author: Author::You,
                text: "Attempt 2 follow-up prompt.".to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: a2_err_id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: attempt2_error_text.to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        child.session.status = SessionStatus::Error;
        child.session.preview = "attempt 2 runtime error".to_owned();
    }
    fup_state
        .refresh_delegation_for_child_session(&fup_created.delegation.child_session_id)
        .expect("attempt 2 error should settle");
    let fup_compact = fup_state
        .get_delegation_result(&fup_parent, &fup_created.delegation.id)
        .expect("attempt 2 compact result should be readable");
    assert_eq!(fup_compact.result.status, DelegationStatus::Failed);
    assert_eq!(fup_compact.result.summary, "attempt 2 runtime error");
    {
        let inner = fup_state.inner.lock().expect("state mutex poisoned");
        let record = inner
            .delegations
            .iter()
            .find(|record| record.id == fup_created.delegation.id)
            .expect("attempt 2 delegation record should exist");
        assert!(
            record.attempt.failed_output_message_id.is_none(),
            "prior-attempt High packet must never be pinned across user-prompt boundary"
        );
    }
    let fup_raw = fup_state
        .get_delegation_result_output(&fup_parent, &fup_created.delegation.id, 0, 4096)
        .expect("attempt 2 paged output should return attempt 2 error text");
    assert!(!fup_raw.summary_fallback);
    assert_eq!(fup_raw.output, attempt2_error_text);

    let _ = fs::remove_file(exp_state.persistence_path.as_path());
    let _ = fs::remove_file(rev_state.persistence_path.as_path());
    let _ = fs::remove_file(clean_state.persistence_path.as_path());
    let _ = fs::remove_file(corrected_state.persistence_path.as_path());
    let _ = fs::remove_file(fup_state.persistence_path.as_path());
}
