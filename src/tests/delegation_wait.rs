//! Delegation wait and fan-in tests split from `delegations.rs`.
//!
//! This module owns delegation wait scheduling, consumption, parent resume, and
//! restart reconciliation coverage. It deliberately does not own persistence
//! delta, read-only enforcement, or result recovery tests.

use super::delegation_support::{
    boot_on_delegation_root, finish_delegation_child_with_assistant_text,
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
    let state = test_app_state();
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

    // Case 2: Error-state child must preserve the latest-only fence and must not
    // fall back past newer error text to an older packet.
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
    assert_eq!(response.result.findings_incomplete, Some(true));
    let raw = state
        .get_delegation_result_output(&parent_id, &created.delegation.id, 0, 4096)
        .unwrap();
    assert_eq!(raw.output, error_text);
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
        let state = test_app_state();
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
    let state = test_app_state();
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
    let removal_state = test_app_state();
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
    let state = test_app_state();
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
    let legacy_state = test_app_state();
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
    let cold_state = test_app_state();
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
    let state = test_app_state();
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
    record.result = Some(delegation_result_from_review_envelope(&envelope));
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

    let result = queue_delegation_wait_resume_locked(
        &mut inner,
        &parent_session_id,
        "workflow resume queued during boot".to_owned(),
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
    let state = test_app_state();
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
        delegation.result = Some(DelegationResult {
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
        });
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
    let (state, input_rx) =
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

    finish_delegation_child_with_assistant_text(
        &state,
        &created.delegation.child_session_id,
        "## Result\n\nStatus: completed\n\nSummary:\nThe independent review is ready to act on.",
    );
    state
        .refresh_delegation_for_child_session(&created.delegation.child_session_id)
        .expect("child completion should resume the parent");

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
    let state = test_app_state();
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

    state
        .kill_session(&created.delegation.child_session_id)
        .expect("child session removal should succeed");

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
        record.result = Some(DelegationResult {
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
        });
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
            record.result = Some(DelegationResult {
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
            });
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
