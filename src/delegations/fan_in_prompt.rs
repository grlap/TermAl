// The resume prompt a parent receives when a delegation wait settles: one
// section per child, compacted to the prompt's byte limit.
// Owns: the section text, its compaction and the limit. Does not own when a
// wait settles or how the prompt is queued (waits.rs). New file, split from
// delegations.rs.

use crate::acceptance::acceptance_evaluation_outcome_line;
use crate::delegations::attempt_state::{
    delegation_current_hold, delegation_hold_reason_label, delegation_wait_hold_section,
};
use crate::delegations::read::{
    OriginalOutputAvailability, delegation_is_legacy_canceled_with_unconfirmed_attribution,
    delegation_is_legacy_failed_reviewer_with_unconfirmed_attribution,
    delegation_uses_transcript_completeness_provenance,
};
use crate::delegations::result_view::{
    delegation_result_for_record, quote_markdown_block, truncate_to_byte_limit_with_marker,
};
use crate::delegations::{
    DELEGATION_WAIT_RESUME_TRUNCATED_MARKER, MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES,
};
use crate::wire::{
    DelegationFinding, DelegationHold, DelegationMode, DelegationRecord, DelegationStatus,
    DelegationWaitMode, DelegationWaitRecord, public_delegation_status,
};
use std::collections::BTreeMap;

#[cfg(test)]
pub(crate) fn build_delegation_wait_resume_prompt(
    wait: &DelegationWaitRecord,
    records: &[&DelegationRecord],
    terminal_records: &[&DelegationRecord],
    held_records: &[&DelegationRecord],
) -> String {
    build_delegation_wait_resume_prompt_with_availability(
        wait,
        records,
        terminal_records,
        held_records,
        |_| OriginalOutputAvailability::Available,
    )
}

const FAN_IN_COMPACT_BULK_FIELD_THRESHOLD_BYTES: usize = 512;
const FAN_IN_COMPACT_SUMMARY_SOFT_BYTES: usize = 512;
const FAN_IN_COMPACT_SUMMARY_HARD_BYTES: usize = 160;
const FAN_IN_COMPACT_TITLE_BYTES: usize = 256;
const FAN_IN_COMPACT_FINDING_LINE_BYTES: usize = 240;
const FAN_IN_COMPACT_FINDINGS_SOFT_BYTES: usize = 2048;
const FAN_IN_COMPACT_HOLD_DETAIL_BYTES: usize = 512;

pub(super) fn build_delegation_wait_resume_prompt_with_availability(
    wait: &DelegationWaitRecord,
    records: &[&DelegationRecord],
    terminal_records: &[&DelegationRecord],
    held_records: &[&DelegationRecord],
    original_output_availability: impl Fn(&DelegationRecord) -> OriginalOutputAvailability,
) -> String {
    let attention_required = !held_records.is_empty();
    let title = wait.title.as_deref().unwrap_or(if attention_required {
        "Delegation wait needs attention"
    } else {
        "Delegation wait completed"
    });
    let mode = match wait.mode {
        DelegationWaitMode::Any => "any",
        DelegationWaitMode::All => "all",
    };
    let outcome = if attention_required {
        "attentionRequired"
    } else {
        "completed"
    };
    let mut section_parts = terminal_records
        .iter()
        .map(|delegation| {
            delegation_wait_result_section_parts(
                delegation,
                original_output_availability(delegation),
            )
        })
        .collect::<Vec<_>>();
    let full_held_sections = held_records
        .iter()
        .filter_map(|delegation| {
            delegation_current_hold(delegation)
                .map(|hold| delegation_wait_hold_section(delegation, hold))
        })
        .collect::<Vec<_>>();
    let assemble = |budgeted: bool,
                    compact_titles: bool,
                    sections: &[DelegationWaitResultSectionParts],
                    held_sections: &[String]|
     -> String {
        let rendered_title = if compact_titles {
            truncate_to_byte_limit_with_marker(title.to_owned(), FAN_IN_COMPACT_TITLE_BYTES, "...")
        } else {
            title.to_owned()
        };
        let overview = records
            .iter()
            .map(|delegation| {
                let hold = delegation_current_hold(delegation).map_or_else(String::new, |hold| {
                    format!(
                        " ({}, hold generation {})",
                        delegation_hold_reason_label(hold.reason),
                        hold.generation
                    )
                });
                let item_title = if compact_titles {
                    truncate_to_byte_limit_with_marker(
                        delegation.title.clone(),
                        FAN_IN_COMPACT_TITLE_BYTES,
                        "...",
                    )
                } else {
                    delegation.title.clone()
                };
                format!(
                    "- `{}`: {}{hold} - {item_title}",
                    delegation.id,
                    delegation_status_label(public_delegation_status(delegation)),
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let results = if sections.is_empty() {
            "- None yet".to_owned()
        } else {
            sections
                .iter()
                .map(|section| section.render(budgeted, compact_titles))
                .collect::<Vec<_>>()
                .join("\n\n---\n\n")
        };
        let mut prompt = format!(
            "{rendered_title}\n\nWait id: `{}`\nMode: `{mode}`\nWait outcome: `{outcome}`\nParent session: `{}`\n\nDelegations:\n{}\n\nResults:\n{}",
            wait.id, wait.parent_session_id, overview, results
        );
        if attention_required {
            let held = held_sections.join("\n\n---\n\n");
            prompt.push_str(&format!(
                "\n\nNeeds attention (held, not completed; this wait has ended):\n{held}"
            ));
        }
        prompt
    };

    let full_prompt = assemble(false, false, &section_parts, &full_held_sections);
    if full_prompt.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES {
        return full_prompt;
    }

    // Progressive, priority-preserving compaction within the 64 KiB fan-in cap:
    // trim bulk low-priority fields (Notes, Changed files, Summary) across
    // terminal sections before condensing Findings, while preserving every
    // delegation's findings/incomplete/original-availability disclosures and
    // any held-child attention sections.
    let mut held_sections = full_held_sections;
    let mut compact_titles = false;

    // 1a. Omit oversized Notes sections (> 512 B) first so small host notes survive.
    for section in &mut section_parts {
        if section.notes_rendered_bytes() > FAN_IN_COMPACT_BULK_FIELD_THRESHOLD_BYTES {
            section.omit_notes();
        }
    }
    let candidate = assemble(true, compact_titles, &section_parts, &held_sections);
    if candidate.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES {
        return candidate;
    }

    // 1b. Omit remaining non-empty Notes sections.
    for section in &mut section_parts {
        section.omit_notes();
    }
    let candidate = assemble(true, compact_titles, &section_parts, &held_sections);
    if candidate.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES {
        return candidate;
    }

    // 2a. Omit oversized Changed files sections (> 512 B), then remaining non-empty ones.
    for section in &mut section_parts {
        if section.changed_files_rendered_bytes() > FAN_IN_COMPACT_BULK_FIELD_THRESHOLD_BYTES {
            section.omit_changed_files();
        }
    }
    let candidate = assemble(true, compact_titles, &section_parts, &held_sections);
    if candidate.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES {
        return candidate;
    }
    for section in &mut section_parts {
        section.omit_changed_files();
    }
    let candidate = assemble(true, compact_titles, &section_parts, &held_sections);
    if candidate.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES {
        return candidate;
    }

    // 3. Truncate oversized Summary blocks while keeping quote-prefixing when incomplete.
    for limit in [
        FAN_IN_COMPACT_SUMMARY_SOFT_BYTES,
        FAN_IN_COMPACT_SUMMARY_HARD_BYTES,
    ] {
        for section in &mut section_parts {
            section.truncate_summary(limit);
        }
        let candidate = assemble(true, compact_titles, &section_parts, &held_sections);
        if candidate.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES {
            return candidate;
        }
    }

    // 4. Bound oversized titles and held-child Detail lines while keeping all hold metadata.
    compact_titles = true;
    held_sections = held_records
        .iter()
        .filter_map(|delegation| {
            delegation_current_hold(delegation)
                .map(|hold| compact_delegation_wait_hold_section(delegation, hold))
        })
        .collect();
    let candidate = assemble(true, compact_titles, &section_parts, &held_sections);
    if candidate.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES {
        return candidate;
    }

    // 5a. Cap individual long finding messages on large finding lists first, then all lists.
    for section in &mut section_parts {
        if section.findings_rendered_bytes() > FAN_IN_COMPACT_FINDINGS_SOFT_BYTES {
            section.cap_finding_lines(FAN_IN_COMPACT_FINDING_LINE_BYTES);
        }
    }
    let candidate = assemble(true, compact_titles, &section_parts, &held_sections);
    if candidate.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES {
        return candidate;
    }
    for section in &mut section_parts {
        section.cap_finding_lines(FAN_IN_COMPACT_FINDING_LINE_BYTES);
    }
    let candidate = assemble(true, compact_titles, &section_parts, &held_sections);
    if candidate.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES {
        return candidate;
    }

    // 5b. Condense the largest uncondensed findings sections to exact severity
    // counts one by one (always preserving incomplete/unavailability disclosures)
    // until the combined prompt fits within 64 KiB.
    loop {
        let Some((largest_index, _)) = section_parts
            .iter()
            .enumerate()
            .filter(|(_, section)| section.can_condense_findings())
            .max_by_key(|(_, section)| section.findings_rendered_bytes())
        else {
            break;
        };
        section_parts[largest_index].condense_findings();
        let candidate = assemble(true, compact_titles, &section_parts, &held_sections);
        if candidate.len() <= MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES {
            return candidate;
        }
    }

    assemble(true, compact_titles, &section_parts, &held_sections)
}

fn compact_delegation_wait_hold_section(
    delegation: &DelegationRecord,
    hold: &DelegationHold,
) -> String {
    let mut compact_delegation = delegation.clone();
    compact_delegation.title = truncate_to_byte_limit_with_marker(
        delegation.title.clone(),
        FAN_IN_COMPACT_TITLE_BYTES,
        "...",
    );
    let mut compact_hold = hold.clone();
    compact_hold.detail = truncate_to_byte_limit_with_marker(
        hold.detail.trim().to_owned(),
        FAN_IN_COMPACT_HOLD_DETAIL_BYTES,
        "... [detail truncated; inspect delegation status for full text]",
    );
    delegation_wait_hold_section(&compact_delegation, &compact_hold)
}

fn summarize_delegation_finding_severities(findings: &[DelegationFinding]) -> String {
    const CANONICAL_ORDER: [&str; 5] = ["Critical", "High", "Medium", "Low", "Note"];
    let mut canonical_counts = [0usize; 5];
    let mut other_counts = BTreeMap::<String, usize>::new();
    for finding in findings {
        let trimmed = finding.severity.trim();
        if let Some(position) = CANONICAL_ORDER
            .iter()
            .position(|label| label.eq_ignore_ascii_case(trimmed))
        {
            canonical_counts[position] += 1;
        } else {
            let label = if trimmed.is_empty() {
                "Unspecified".to_owned()
            } else {
                trimmed.to_owned()
            };
            *other_counts.entry(label).or_insert(0) += 1;
        }
    }
    let mut parts = Vec::new();
    for (label, count) in CANONICAL_ORDER.iter().zip(canonical_counts) {
        if count > 0 {
            parts.push(format!("{count} {label}"));
        }
    }
    for (label, count) in other_counts {
        parts.push(format!("{count} {label}"));
    }
    parts.join(", ")
}

struct DelegationWaitResultSectionParts {
    recovery_selector: String,
    header_prefix: String,
    compact_header_prefix: String,
    budgeted_header_prefix: String,
    budgeted_compact_header_prefix: String,
    findings_incomplete: bool,
    raw_summary: String,
    rendered_summary: String,
    incomplete_line: Option<String>,
    finding_lines: Vec<String>,
    finding_lines_truncated: bool,
    finding_count: usize,
    finding_severity_summary: String,
    findings_condensed: bool,
    changed_files_lines: Vec<String>,
    changed_files_omitted_count: Option<usize>,
    notes_lines: Vec<String>,
    notes_omitted_count: Option<usize>,
    footer: String,
}

impl DelegationWaitResultSectionParts {
    fn notes_rendered_bytes(&self) -> usize {
        if self.notes_omitted_count.is_some() || self.notes_lines.is_empty() {
            0
        } else {
            self.notes_lines.iter().map(|line| line.len() + 1).sum()
        }
    }

    fn omit_notes(&mut self) {
        if self.notes_omitted_count.is_none() && !self.notes_lines.is_empty() {
            self.notes_omitted_count = Some(self.notes_lines.len());
            self.notes_lines.clear();
        }
    }

    fn changed_files_rendered_bytes(&self) -> usize {
        if self.changed_files_omitted_count.is_some() || self.changed_files_lines.is_empty() {
            0
        } else {
            self.changed_files_lines
                .iter()
                .map(|line| line.len() + 1)
                .sum()
        }
    }

    fn omit_changed_files(&mut self) {
        if self.changed_files_omitted_count.is_none() && !self.changed_files_lines.is_empty() {
            self.changed_files_omitted_count = Some(self.changed_files_lines.len());
            self.changed_files_lines.clear();
        }
    }

    fn truncate_summary(&mut self, max_bytes: usize) {
        if self.raw_summary.len() <= max_bytes {
            return;
        }
        let marker = format!(
            "... [summary truncated to fit fan-in budget; retrieve with `termal_get_session_result` using {}]",
            self.recovery_selector
        );
        let truncated = truncate_to_byte_limit_with_marker(
            self.raw_summary.clone(),
            max_bytes.max(marker.len() + 32),
            &marker,
        );
        self.rendered_summary = if self.findings_incomplete {
            quote_markdown_block(&truncated)
        } else {
            truncated
        };
    }

    fn findings_rendered_bytes(&self) -> usize {
        if self.findings_condensed {
            0
        } else {
            self.finding_lines.iter().map(|line| line.len() + 1).sum()
        }
    }

    fn cap_finding_lines(&mut self, max_line_bytes: usize) {
        if self.findings_condensed {
            return;
        }
        for line in &mut self.finding_lines {
            if line.len() > max_line_bytes {
                *line = truncate_to_byte_limit_with_marker(line.clone(), max_line_bytes, "...");
                self.finding_lines_truncated = true;
            }
        }
    }

    fn can_condense_findings(&self) -> bool {
        !self.findings_condensed && !self.finding_lines.is_empty()
    }

    fn condense_findings(&mut self) {
        if !self.can_condense_findings() {
            return;
        }
        self.findings_condensed = true;
        self.finding_lines.clear();
        self.finding_lines_truncated = false;
    }

    fn render(&self, budgeted: bool, compact_titles: bool) -> String {
        let mut findings = Vec::new();
        if let Some(incomplete_line) = self.incomplete_line.as_ref() {
            findings.push(incomplete_line.clone());
        }
        if self.findings_condensed {
            findings.push(format!(
                "- Findings condensed to fit fan-in budget ({}; total {}). Retrieve the full findings list with `termal_get_session_result` using {}.",
                self.finding_severity_summary, self.finding_count, self.recovery_selector
            ));
        } else {
            findings.extend(self.finding_lines.iter().cloned());
            if self.finding_lines_truncated {
                findings.push(format!(
                    "- Finding details truncated to fit fan-in budget; retrieve the full findings list with `termal_get_session_result` using {}.",
                    self.recovery_selector
                ));
            }
        }
        let findings = if findings.is_empty() {
            "- None".to_owned()
        } else {
            findings.join("\n")
        };
        let changed_files = if let Some(omitted) = self.changed_files_omitted_count {
            format!(
                "- {omitted} changed file(s) omitted to fit fan-in budget; retrieve with `termal_get_session_result` using {}.",
                self.recovery_selector
            )
        } else if self.changed_files_lines.is_empty() {
            "- None".to_owned()
        } else {
            self.changed_files_lines.join("\n")
        };
        let notes = if let Some(omitted) = self.notes_omitted_count {
            format!(
                "- {omitted} note(s) omitted to fit fan-in budget; retrieve with `termal_get_session_result` using {}.",
                self.recovery_selector
            )
        } else if self.notes_lines.is_empty() {
            "- None".to_owned()
        } else {
            self.notes_lines.join("\n")
        };
        let header = match (budgeted, compact_titles) {
            (false, false) => &self.header_prefix,
            (false, true) => &self.compact_header_prefix,
            (true, false) => &self.budgeted_header_prefix,
            (true, true) => &self.budgeted_compact_header_prefix,
        };
        format!(
            "{header}\n\nSummary:\n{}\n\nFindings:\n{findings}\n\nChanged files:\n{changed_files}\n\nNotes:\n{notes}{}",
            self.rendered_summary, self.footer
        )
    }
}

pub(crate) fn limit_delegation_wait_resume_prompt(prompt: String) -> String {
    truncate_to_byte_limit_with_marker(
        prompt,
        MAX_DELEGATION_WAIT_RESUME_PROMPT_BYTES,
        DELEGATION_WAIT_RESUME_TRUNCATED_MARKER,
    )
}

#[cfg(test)]
pub(crate) fn delegation_wait_result_section(delegation: &DelegationRecord) -> String {
    delegation_wait_result_section_parts(delegation, OriginalOutputAvailability::Available)
        .render(false, false)
}

fn delegation_wait_result_section_parts(
    delegation: &DelegationRecord,
    state_original_output_availability: OriginalOutputAvailability,
) -> DelegationWaitResultSectionParts {
    let normalized = delegation_result_for_record(delegation);
    let result = normalized.as_deref();
    let summary = result
        .map(|result| result.summary.trim())
        .filter(|summary| !summary.is_empty())
        .unwrap_or("No result summary was recorded.");
    let evidence = result.map_or_else(
        || "unavailable (no result was recorded)".to_owned(),
        |result| {
            let command_count = result.commands_run.len();
            let command_errors = result
                .commands_run
                .iter()
                .filter(|command| command.status == "error")
                .count();
            let command_unfinished = result
                .commands_run
                .iter()
                .filter(|command| !matches!(command.status.as_str(), "success" | "error"))
                .count();
            let inspected_count = result.files_inspected.len();
            format!("recorded commands: {command_count}; errors: {command_errors}; unfinished/unknown: {command_unfinished}; inspected files: {inspected_count}")
        },
    );
    let changed_files_lines = result
        .map(|result| {
            result
                .changed_files
                .iter()
                .map(|path| format!("- `{path}`"))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let finding_count = result.map_or(0, |result| result.findings.len());
    let finding_severity_summary = result
        .map(|result| summarize_delegation_finding_severities(&result.findings))
        .unwrap_or_default();
    let finding_lines = result
        .map(|result| {
            result
                .findings
                .iter()
                .map(format_delegation_finding)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let notes_lines = result
        .map(|result| {
            result
                .notes
                .iter()
                .map(|note| format!("- {note}"))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let worker_output_unavailable =
        result.is_some_and(|result| result.worker_output_unavailable == Some(true));
    let original_output_availability = if worker_output_unavailable
        || delegation.attempt.original_output_unavailable
        || state_original_output_availability == OriginalOutputAvailability::Unavailable
    {
        OriginalOutputAvailability::Unavailable
    } else if state_original_output_availability == OriginalOutputAvailability::Available
        && (delegation_is_legacy_canceled_with_unconfirmed_attribution(delegation)
            || delegation_is_legacy_failed_reviewer_with_unconfirmed_attribution(delegation))
    {
        OriginalOutputAvailability::LegacyUnconfirmedAttribution
    } else {
        state_original_output_availability
    };
    let findings_incomplete = result.is_some_and(|result| result.findings_incomplete == Some(true));
    let rendered_summary = if findings_incomplete {
        quote_markdown_block(summary)
    } else {
        summary.to_owned()
    };
    let pinned_reviewer_attempt = (delegation.mode == DelegationMode::Reviewer
        && delegation.review_result_submission_attempt > 0)
        .then_some(delegation.review_result_submission_attempt);
    let incomplete_line = if findings_incomplete {
        Some(if worker_output_unavailable {
            format!(
                "- Findings incomplete. The current-attempt worker transcript is unavailable on the host, so `termal_get_session_result` can only return the summary fallback; inspect child session `{}` separately if its transcript is available.",
                delegation.child_session_id
            )
        } else {
            match original_output_availability {
                OriginalOutputAvailability::Unavailable => format!(
                    "- Findings incomplete. The original child transcript is unavailable on the host (child session `{}` is no longer present or no longer retains the original output), so `termal_get_session_result` can only return the summary fallback.",
                    delegation.child_session_id
                ),
                OriginalOutputAvailability::ColdUnchecked => {
                    if let Some(attempt) = pinned_reviewer_attempt {
                        if delegation.status == DelegationStatus::Canceled {
                            format!(
                                "- Findings incomplete. Child session `{}` has a cold transcript (not checked during fan-in); fetch `{{\"delegationId\":\"{}\",\"submissionAttempt\":{attempt}}}` first (if retention is refused, read `{{\"delegationId\":\"{}\"}}` only after confirming its `submissionAttempt` is {attempt}), check `reviewAttemptProvenance.rawOutputAvailable`, and only when raw output is available pass its `resultId` alongside `submissionAttempt` with `\"outputOffset\":0` and `\"outputLimit\":4096` on every page until `complete` (if `rawOutputAvailable` is false, pinned raw paging is unavailable and only the compact summary remains; for a canceled child, if paged output stops at the host cancellation marker instead of pre-stop output, inspect child session `{}` directly for any pre-stop findings).",
                                delegation.child_session_id,
                                delegation.id,
                                delegation.id,
                                delegation.child_session_id
                            )
                        } else {
                            format!(
                                "- Findings incomplete. Child session `{}` has a cold transcript (not checked during fan-in); fetch `{{\"delegationId\":\"{}\",\"submissionAttempt\":{attempt}}}` first (if retention is refused, read `{{\"delegationId\":\"{}\"}}` only after confirming its `submissionAttempt` is {attempt}), check `reviewAttemptProvenance.rawOutputAvailable`, and only when raw output is available pass its `resultId` alongside `submissionAttempt` with `\"outputOffset\":0` and `\"outputLimit\":4096` on every page until `complete` (if `rawOutputAvailable` is false, pinned raw paging is unavailable and only the compact summary remains).",
                                delegation.child_session_id, delegation.id, delegation.id
                            )
                        }
                    } else if delegation.status == DelegationStatus::Canceled {
                        format!(
                            "- Findings incomplete. Child session `{}` has a cold transcript (not checked during fan-in); try reading the original with `termal_get_session_result` using `{{\"delegationId\":\"{}\",\"outputOffset\":0,\"outputLimit\":4096}}` and page until `complete` (for a canceled child, if paged output stops at the host cancellation marker instead of pre-stop output, inspect child session `{}` directly for any pre-stop findings; `summaryFallback: true` means only the summary fallback remains in the retained cold tail).",
                            delegation.child_session_id, delegation.id, delegation.child_session_id
                        )
                    } else {
                        format!(
                            "- Findings incomplete. Child session `{}` has a cold transcript (not checked during fan-in); try reading the original with `termal_get_session_result` using `{{\"delegationId\":\"{}\",\"outputOffset\":0,\"outputLimit\":4096}}` and page until `complete`, noting that `summaryFallback: true` means only the summary fallback remains in the retained cold tail.",
                            delegation.child_session_id, delegation.id
                        )
                    }
                }
                OriginalOutputAvailability::StopMarkerMasked => format!(
                    "- Findings incomplete. Pre-stop assistant output may exist before the host stop marker; paged `termal_get_session_result` output stops at the cancellation boundary, so inspect child session `{}` directly for any pre-stop findings.",
                    delegation.child_session_id
                ),
                OriginalOutputAvailability::LegacyUnconfirmedAttribution => {
                    let record_kind = if delegation.status == DelegationStatus::Canceled {
                        "legacy canceled record"
                    } else {
                        "legacy failed record"
                    };
                    format!(
                        "- Findings incomplete. Current-attempt attribution is unconfirmed for this {record_kind}, so `termal_get_session_result` can only return the summary fallback (`summaryFallback: true`); child session `{}` remains available on the host as transcript history with unconfirmed attempt attribution and can be inspected separately.",
                        delegation.child_session_id
                    )
                }
                OriginalOutputAvailability::Available => {
                    if let Some(attempt) = pinned_reviewer_attempt {
                        format!(
                            "- Findings incomplete. Read the original with `termal_get_session_result` by fetching `{{\"delegationId\":\"{}\",\"submissionAttempt\":{attempt}}}` first (if retention is refused, read `{{\"delegationId\":\"{}\"}}` only after confirming its `submissionAttempt` is {attempt}), checking `reviewAttemptProvenance.rawOutputAvailable`, and passing its `resultId` alongside `submissionAttempt` with `\"outputOffset\":0` and `\"outputLimit\":4096` on every page until `complete`.",
                            delegation.id, delegation.id
                        )
                    } else {
                        format!(
                            "- Findings incomplete. Read the original with `termal_get_session_result` using `{{\"delegationId\":\"{}\",\"outputOffset\":0,\"outputLimit\":4096}}`, then page until `complete`.",
                            delegation.id
                        )
                    }
                }
            }
        })
    } else {
        None
    };

    let full_output_guidance = match original_output_availability {
        OriginalOutputAvailability::Unavailable => {
            if findings_incomplete {
                " Original child output is unavailable on the host (summary fallback only; findings may be incomplete).".to_owned()
            } else {
                " Original child output is unavailable on the host (summary fallback only).".to_owned()
            }
        }
        OriginalOutputAvailability::ColdUnchecked => {
            if delegation.status == DelegationStatus::Canceled {
                if findings_incomplete {
                    format!(
                        " Child transcript is cold on disk (not checked during fan-in); try `\"outputOffset\":0` and `\"outputLimit\":4096` and page with `nextOffsetBytes` until `complete` (for a canceled child, if paged output stops at the host cancellation marker, inspect child session `{}` directly for pre-stop output; if the original is no longer in the retained cold tail, the endpoint returns only the summary fallback (`summaryFallback: true`) and findings may be incomplete).",
                        delegation.child_session_id
                    )
                } else {
                    format!(
                        " Child transcript is cold on disk (not checked during fan-in); try `\"outputOffset\":0` and `\"outputLimit\":4096` and page with `nextOffsetBytes` until `complete` (for a canceled child, if paged output stops at the host cancellation marker, inspect child session `{}` directly for pre-stop output; returns summary fallback if the original is no longer in the retained cold tail).",
                        delegation.child_session_id
                    )
                }
            } else if findings_incomplete {
                " Child transcript is cold on disk (not checked during fan-in); try `\"outputOffset\":0` and `\"outputLimit\":4096` and page with `nextOffsetBytes` until `complete`, noting that if the original is no longer in the retained cold tail, the endpoint returns only the summary fallback (`summaryFallback: true`) and findings may be incomplete.".to_owned()
            } else {
                " Child transcript is cold on disk (not checked during fan-in); try `\"outputOffset\":0` and `\"outputLimit\":4096` and page with `nextOffsetBytes` until `complete` (returns summary fallback if the original is no longer in the retained cold tail).".to_owned()
            }
        }
        OriginalOutputAvailability::StopMarkerMasked => format!(
            " Paged output stops at the host cancellation marker; inspect child session `{}` directly for pre-stop output.",
            delegation.child_session_id
        ),
        OriginalOutputAvailability::LegacyUnconfirmedAttribution => {
            let record_kind = if delegation.status == DelegationStatus::Canceled {
                "legacy canceled record"
            } else {
                "legacy failed record"
            };
            format!(
                " Current-attempt attribution is unconfirmed for this {record_kind} (summary fallback only; findings may be incomplete); child session `{}` remains available on the host as transcript history with unconfirmed attempt attribution.",
                delegation.child_session_id
            )
        }
        OriginalOutputAvailability::Available => {
            " For full output add `\"outputOffset\":0` and `\"outputLimit\":4096`, then page with `nextOffsetBytes` until `complete`.".to_owned()
        }
    };
    let status_label = delegation_status_label(delegation.status);
    let recovery_selector = if let Some(attempt) = pinned_reviewer_attempt {
        format!(
            "`{{\"delegationId\":\"{}\",\"submissionAttempt\":{attempt}}}` (if retention is refused, read `{{\"delegationId\":\"{}\"}}` only after confirming its `submissionAttempt` is {attempt})",
            delegation.id, delegation.id
        )
    } else {
        format!("`{{\"delegationId\":\"{}\"}}`", delegation.id)
    };
    let budgeted_full_output_guidance = if pinned_reviewer_attempt.is_some() {
        match original_output_availability {
            OriginalOutputAvailability::Available => {
                " For full output, fetch that pinned compact result first, check `reviewAttemptProvenance.rawOutputAvailable`, and pass its `resultId` alongside `submissionAttempt` with `\"outputOffset\":0` and `\"outputLimit\":4096` on every page until `complete`.".to_owned()
            }
            OriginalOutputAvailability::ColdUnchecked => {
                if delegation.status == DelegationStatus::Canceled {
                    format!(
                        " Child transcript is cold on disk (not checked during fan-in); fetch that pinned compact result first, check `reviewAttemptProvenance.rawOutputAvailable`, and only when raw output is available pass its `resultId` alongside `submissionAttempt` with `\"outputOffset\":0` and `\"outputLimit\":4096` on every page until `complete` (if `rawOutputAvailable` is false, pinned raw paging is unavailable and only the compact summary remains; for a canceled child, if paged output stops at the host cancellation marker, inspect child session `{}` directly for pre-stop output).",
                        delegation.child_session_id
                    )
                } else {
                    " Child transcript is cold on disk (not checked during fan-in); fetch that pinned compact result first, check `reviewAttemptProvenance.rawOutputAvailable`, and only when raw output is available pass its `resultId` alongside `submissionAttempt` with `\"outputOffset\":0` and `\"outputLimit\":4096` on every page until `complete` (if `rawOutputAvailable` is false, pinned raw paging is unavailable and only the compact summary remains).".to_owned()
                }
            }
            _ => full_output_guidance.clone(),
        }
    } else {
        full_output_guidance.clone()
    };
    let pin_unbudgeted_header = delegation_uses_transcript_completeness_provenance(delegation)
        && pinned_reviewer_attempt.is_some();
    let unbudgeted_selector = if pin_unbudgeted_header {
        recovery_selector.as_str()
    } else {
        ""
    };
    let unbudgeted_full_output_guidance = if pin_unbudgeted_header {
        &budgeted_full_output_guidance
    } else {
        &full_output_guidance
    };
    let header_prefix = if pin_unbudgeted_header {
        format!(
            "### {} (`{}`)\n\nStatus: {status_label}\nChild session: `{}`\nEvidence: {evidence}. Retrieve lists with `termal_get_session_result` using {unbudgeted_selector}.{unbudgeted_full_output_guidance}",
            delegation.title, delegation.id, delegation.child_session_id
        )
    } else {
        format!(
            "### {} (`{}`)\n\nStatus: {status_label}\nChild session: `{}`\nEvidence: {evidence}. Retrieve lists with `termal_get_session_result` using `{{\"delegationId\":\"{}\"}}`.{full_output_guidance}",
            delegation.title, delegation.id, delegation.child_session_id, delegation.id
        )
    };
    let budgeted_header_prefix = format!(
        "### {} (`{}`)\n\nStatus: {status_label}\nChild session: `{}`\nEvidence: {evidence}. Retrieve lists with `termal_get_session_result` using {recovery_selector}.{budgeted_full_output_guidance}",
        delegation.title, delegation.id, delegation.child_session_id
    );
    let compact_title = truncate_to_byte_limit_with_marker(
        delegation.title.clone(),
        FAN_IN_COMPACT_TITLE_BYTES,
        "...",
    );
    let compact_header_prefix = if pin_unbudgeted_header {
        format!(
            "### {compact_title} (`{}`)\n\nStatus: {status_label}\nChild session: `{}`\nEvidence: {evidence}. Retrieve lists with `termal_get_session_result` using {unbudgeted_selector}.{unbudgeted_full_output_guidance}",
            delegation.id, delegation.child_session_id
        )
    } else {
        format!(
            "### {compact_title} (`{}`)\n\nStatus: {status_label}\nChild session: `{}`\nEvidence: {evidence}. Retrieve lists with `termal_get_session_result` using `{{\"delegationId\":\"{}\"}}`.{full_output_guidance}",
            delegation.id, delegation.child_session_id, delegation.id
        )
    };
    let budgeted_compact_header_prefix = format!(
        "### {compact_title} (`{}`)\n\nStatus: {status_label}\nChild session: `{}`\nEvidence: {evidence}. Retrieve lists with `termal_get_session_result` using {recovery_selector}.{budgeted_full_output_guidance}",
        delegation.id, delegation.child_session_id
    );
    let mut footer = String::new();
    if let Some(result) =
        result.filter(|result| result.base_revision.is_some() || result.worktree_path.is_some())
    {
        footer.push_str(&format!(
            "\n\nHost-recorded worker source (workspace locator, not a snapshot):\nBase revision: `{}`\nWorktree path: `{}`",
            result.base_revision.as_deref().unwrap_or("unavailable"),
            result.worktree_path.as_deref().unwrap_or("unavailable"),
        ));
    }
    if let Some(result) = result.filter(|result| {
        !result.observed_workspace_changes.is_empty()
            || result.observed_workspace_changes_omitted > 0
    }) {
        footer.push_str(&format!(
            "\n\nChanges observed in the workspace during the run (not attributed to the child): {} paths retained; {} additional paths omitted. Retrieve retained paths with `termal_get_session_result`.",
            result.observed_workspace_changes.len(), result.observed_workspace_changes_omitted,
        ));
    }
    // The child's prose is not the record: say what the tracker accepted.
    if let Some(evaluation) = delegation.acceptance_evaluation.as_ref() {
        footer.push_str("\n\n");
        footer.push_str(&acceptance_evaluation_outcome_line(evaluation));
    }
    DelegationWaitResultSectionParts {
        recovery_selector,
        header_prefix,
        compact_header_prefix,
        budgeted_header_prefix,
        budgeted_compact_header_prefix,
        findings_incomplete,
        raw_summary: summary.to_owned(),
        rendered_summary,
        incomplete_line,
        finding_lines,
        finding_lines_truncated: false,
        finding_count,
        finding_severity_summary,
        findings_condensed: false,
        changed_files_lines,
        changed_files_omitted_count: None,
        notes_lines,
        notes_omitted_count: None,
        footer,
    }
}

pub(crate) fn format_delegation_finding(finding: &DelegationFinding) -> String {
    let location = match (finding.file.as_deref(), finding.line) {
        (Some(file), Some(line)) => format!(" `{file}:{line}`"),
        (Some(file), None) => format!(" `{file}`"),
        (None, Some(line)) => format!(" line {line}"),
        (None, None) => String::new(),
    };
    format!("- {}{} - {}", finding.severity, location, finding.message)
}

pub(crate) fn delegation_status_label(status: DelegationStatus) -> &'static str {
    match status {
        DelegationStatus::Queued => "queued",
        DelegationStatus::Running => "running",
        DelegationStatus::Held => "held",
        DelegationStatus::Completed => "completed",
        DelegationStatus::Failed => "failed",
        DelegationStatus::Canceled => "canceled",
    }
}
