// Owns semantic parsing and degraded-result synthesis for ordinary delegated
// child result packets. Reviewer results come only from the validated mailbox
// submission contract and never use this prose parser as terminal truth.
// Does not own delegation lifecycle, persistence, repair admission, or parent
// card updates.
// Split from src/delegations.rs so packet-format tolerance can evolve without
// growing the delegation coordinator further.
// Summary diagnostics use a closed whole-sentence POSITIVE/CLEAN/UNRESOLVED
// classification, never finding authority. Only complete CLEAN templates are
// silent; unknown attached severities remain visible, highest rank first.
// Count-clause guards only add visibility; preamble recovery stays unchanged.

use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DelegationResultSection {
    Summary,
    Findings,
    Notes,
    FilesInspected,
    Ignored,
}

pub(crate) fn parse_delegation_result_packet(text: &str) -> Option<ParsedDelegationResult> {
    let search_window = delegation_result_search_window(text);
    let result_marker_start = delegation_result_marker_start(search_window)?;
    let preamble = &search_window[..result_marker_start];
    let mut lines = search_window[result_marker_start..].lines();
    lines.next()?;

    let mut status = None;
    let mut summary_lines = Vec::new();
    let mut finding_lines = Vec::new();
    let mut finding_review_lines = Vec::new();
    let mut other_packet_lines = Vec::new();
    let mut note_lines: Vec<String> = Vec::new();
    let mut files_inspected = Vec::new();
    let mut section: Option<DelegationResultSection> = None;
    let mut saw_summary_section = false;
    for line in lines {
        let cleaned = line.trim();
        if section.is_none() {
            if let Some((label, value)) = cleaned.split_once(':') {
                match label.trim().to_ascii_lowercase().as_str() {
                    "status" => {
                        status = match value.trim().to_ascii_lowercase().as_str() {
                            "completed" => Some(DelegationStatus::Completed),
                            "failed" => Some(DelegationStatus::Failed),
                            _ => None,
                        };
                        continue;
                    }
                    "summary" => {
                        saw_summary_section = true;
                        section = Some(DelegationResultSection::Summary);
                        other_packet_lines.push("## Summary");
                        if !value.trim().is_empty() {
                            summary_lines.push(value.trim());
                            other_packet_lines.push(value.trim());
                        }
                        continue;
                    }
                    _ => {}
                }
            }
        }

        if let Some(next_section) = delegation_result_section_heading(cleaned) {
            let nested_code_review = section == Some(DelegationResultSection::Findings)
                && next_section == DelegationResultSection::Ignored
                && delegation_review_section_label(cleaned)
                    .is_some_and(|label| is_decorated_code_review_heading(&label));
            if nested_code_review {
                // Some reviewers place their entire Markdown review directly
                // under the packet's `Findings:` label. Keep the review title
                // inside the captured payload so a later `## Actionable`
                // heading can reopen actionable finding capture.
                finding_lines.push(line);
                finding_review_lines.push(line);
                continue;
            }
            if next_section == DelegationResultSection::Summary {
                if saw_summary_section {
                    // The first Summary is the packet's canonical summary.
                    // Nested review prose can contain another Summary heading;
                    // reopening capture there concatenates unrelated text into
                    // the compact parent-card result.
                    section = Some(DelegationResultSection::Ignored);
                    other_packet_lines.push(line);
                    continue;
                }
                saw_summary_section = true;
            }
            if next_section == DelegationResultSection::Findings {
                // Preserve the exact Findings heading line (including `#` depth)
                // so same-level siblings do not look nested under `Findings`.
                finding_review_lines.push(line);
                other_packet_lines.push("## Summary");
            } else {
                other_packet_lines.push(line);
            }
            section = Some(next_section);
            continue;
        }
        if cleaned.starts_with('#') {
            match section {
                Some(DelegationResultSection::Summary) => {
                    summary_lines.push(line);
                    other_packet_lines.push(line);
                }
                Some(DelegationResultSection::Findings) => {
                    finding_lines.push(line);
                    finding_review_lines.push(line);
                }
                Some(DelegationResultSection::Notes) => {
                    note_lines.push(line.to_owned());
                    other_packet_lines.push(line);
                }
                Some(DelegationResultSection::FilesInspected)
                | Some(DelegationResultSection::Ignored)
                | None => {
                    other_packet_lines.push(line);
                }
            }
            continue;
        }

        match section {
            Some(DelegationResultSection::Summary) => {
                summary_lines.push(line);
                other_packet_lines.push(line);
            }
            Some(DelegationResultSection::Findings) => {
                finding_lines.push(line);
                finding_review_lines.push(line);
            }
            Some(DelegationResultSection::Notes) => {
                note_lines.push(line.to_owned());
                other_packet_lines.push(line);
            }
            Some(DelegationResultSection::FilesInspected) => {
                if let Some(path) = parse_delegation_inspected_path(line) {
                    files_inspected.push(path);
                }
                other_packet_lines.push(line);
            }
            Some(DelegationResultSection::Ignored) | None => {
                other_packet_lines.push(line);
            }
        }
    }

    let status = status?;
    let summary = summary_lines.join("\n").trim().to_owned();
    let summary = if summary.is_empty() {
        match status {
            DelegationStatus::Completed => "Delegation completed.".to_owned(),
            DelegationStatus::Failed => "Delegation failed.".to_owned(),
            _ => String::new(),
        }
    } else {
        summary
    };

    // Reviewer agents commonly keep their full Markdown review inside the
    // packet's Findings section (Actionable/Informational subsections, tables,
    // bold severities, and so on). Prefer that structured review parser before
    // falling back to the compact one-line packet format.
    let findings_review = finding_review_lines.join("\n");
    let (mut findings, mut findings_incomplete) =
        parse_delegation_review_findings_impl(&findings_review, true);
    let findings_explicitly_empty = delegation_result_findings_explicitly_empty(&finding_lines);
    let findings_refer_to_prior_sections = findings
        .iter()
        .any(delegation_finding_refers_to_prior_sections)
        || delegation_finding_lines_refer_to_prior_sections(&finding_lines);
    findings.retain(|finding| !delegation_finding_refers_to_prior_sections(finding));
    // An explicit empty Findings section is authoritative: summary wording
    // alone never yields an actionable finding, because prose cannot reliably
    // tell a finding count from other numbers. When the summary appears to
    // claim findings anyway, the structured findings the reviewer wrote in the
    // preamble are recovered exactly as before (the summary read as before),
    // and the contradiction is never hidden: a non-actionable note names it
    // and directs the parent to the full output (the summary read clause by
    // clause, so a step label such as "Criterion 2: pass." raises no note).
    let contradictory_empty_findings = findings_explicitly_empty
        && delegation_result_summary_reports_findings(&summary, DelegationSummaryReading::AsBefore);
    let contradiction_note = findings_explicitly_empty
        && delegation_result_summary_reports_findings(&summary, DelegationSummaryReading::ForNote);
    let (mut preamble_findings, preamble_incomplete) =
        parse_delegation_review_findings_impl(preamble, false);
    findings_incomplete |= preamble_incomplete;
    if (!findings_explicitly_empty || contradictory_empty_findings)
        && (findings.is_empty() || findings_refer_to_prior_sections)
    {
        if !preamble_findings.is_empty() {
            preamble_findings.extend(findings);
            findings = preamble_findings;
            findings_incomplete |= dedupe_and_bound_delegation_findings(&mut findings);
        } else if findings_refer_to_prior_sections && findings.is_empty() {
            return None;
        }
    } else {
        findings_incomplete |= !preamble_findings.is_empty();
    }
    let other_packet_text = other_packet_lines.join("\n");
    let (other_packet_findings, other_packet_incomplete) =
        parse_delegation_review_findings_impl(&other_packet_text, false);
    findings_incomplete |= other_packet_incomplete || !other_packet_findings.is_empty();
    findings_incomplete |= search_window.len() != text.len()
        || findings_refer_to_prior_sections
        || (findings.is_empty() && (!findings_explicitly_empty || contradiction_note));

    let mut notes = note_lines
        .iter()
        .filter_map(|line| parse_delegation_note_line(line))
        .collect::<Vec<_>>();
    if contradiction_note {
        notes.push(delegation_result_summary_contradiction_note(&summary));
    }

    Some(ParsedDelegationResult {
        status,
        summary: compact_delegation_result_summary(&summary),
        findings,
        findings_incomplete,
        files_inspected,
        notes,
    })
}

/// How the summary heuristic reads a summary's counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DelegationSummaryReading {
    /// As before the clause rule: one clause, any positive number near a
    /// finding word counts. It decides whether preamble findings are recovered,
    /// so their recovery is unchanged.
    AsBefore,
    /// Closed sentence classification for diagnostics. Original clause counts
    /// can also add a non-actionable note, with step labels excluded.
    ForNote,
}

/// The original count clauses: punctuation separates tallies, but a colon
/// still leaves "Issues found: 2" together. Recovery keeps one clause.
pub(crate) fn delegation_result_summary_tokens(
    summary: &str,
    reading: DelegationSummaryReading,
) -> (Vec<String>, Vec<usize>) {
    let mut tokens = Vec::new();
    let mut clauses = Vec::new();
    let mut clause = 0;
    let mut current = String::new();
    for character in summary.chars() {
        if character.is_ascii_alphanumeric() {
            current.push(character.to_ascii_lowercase());
        } else {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
                clauses.push(clause);
            }
            if reading == DelegationSummaryReading::ForNote
                && matches!(character, ',' | ';' | '.' | '!' | '?')
            {
                clause += 1;
            }
        }
    }
    if !current.is_empty() {
        tokens.push(current);
        clauses.push(clause);
    }
    (tokens, clauses)
}

pub(crate) fn delegation_result_summary_reports_findings(
    summary: &str,
    reading: DelegationSummaryReading,
) -> bool {
    if reading == DelegationSummaryReading::ForNote {
        return delegation_result_note_summary(summary).0;
    }
    let (owned_tokens, clauses) = delegation_result_summary_tokens(summary, reading);
    let tokens = owned_tokens.iter().map(String::as_str).collect::<Vec<_>>();
    if delegation_result_summary_reported_severity(&tokens, &clauses, reading).is_some() {
        return true;
    }

    tokens.iter().enumerate().any(|(index, token)| {
        if !delegation_result_token_is_finding_noun(token) {
            return false;
        }

        let context_start = index.saturating_sub(4);
        let context_end = (index + 5).min(tokens.len());
        let before = &tokens[context_start..index];
        let after = &tokens[index + 1..context_end];
        if before
            .iter()
            .any(|token| matches!(*token, "no" | "not" | "zero" | "without"))
        {
            return false;
        }

        let context = before.iter().chain(after.iter());
        let reports_resolution = context.clone().any(|token| {
            matches!(
                *token,
                "addressed"
                    | "closed"
                    | "corrected"
                    | "eliminated"
                    | "fixed"
                    | "removed"
                    | "repaired"
                    | "resolved"
            )
        });
        let reports_unresolved_work = context.clone().any(|token| {
            matches!(
                *token,
                "open"
                    | "outstanding"
                    | "persist"
                    | "persists"
                    | "remain"
                    | "remaining"
                    | "remains"
                    | "unresolved"
            )
        });
        if reports_resolution && !reports_unresolved_work {
            return false;
        }

        (context_start..context_end)
            .filter(|position| *position != index)
            .any(|position| {
                delegation_result_token_counts_findings(&tokens, &clauses, position, index, reading)
            })
            || before.iter().any(|token| {
                matches!(
                    *token,
                    "actionable" | "critical" | "high" | "low" | "medium"
                )
            })
    })
}

pub(crate) fn delegation_result_summary_reported_severity(
    tokens: &[&str],
    clauses: &[usize],
    reading: DelegationSummaryReading,
) -> Option<&'static str> {
    tokens
        .iter()
        .enumerate()
        .filter_map(|(severity_index, token)| {
            let severity = delegation_result_token_severity(token)?;
            // A severity word is meaningful only when it is attached to
            // "severity" or a finding noun. This excludes incidental prose such
            // as "one module with high complexity" while retaining compact
            // declarations such as "one High-severity issue" and "one high risk".
            let previous = severity_index
                .checked_sub(1)
                .and_then(|index| tokens.get(index));
            let next = tokens.get(severity_index + 1);
            let is_finding_severity = previous.into_iter().chain(next).any(|token| {
                *token == "severity" || delegation_result_token_is_finding_noun(token)
            });
            if !is_finding_severity {
                return None;
            }

            let count_start = severity_index.saturating_sub(4);
            let count_end = (severity_index + 5).min(tokens.len());
            if !(count_start..count_end).any(|position| {
                delegation_result_token_counts_findings(
                    tokens,
                    clauses,
                    position,
                    severity_index,
                    reading,
                )
            }) {
                return None;
            }

            let context_start = severity_index.saturating_sub(7);
            let context_end = (severity_index + 8).min(tokens.len());
            let context = &tokens[context_start..context_end];
            let reports_discovery = context.iter().any(|token| {
                matches!(
                    *token,
                    "detect"
                        | "detected"
                        | "discover"
                        | "discovered"
                        | "find"
                        | "found"
                        | "flag"
                        | "flagged"
                        | "identify"
                        | "identified"
                        | "report"
                        | "reported"
                        | "uncover"
                        | "uncovered"
                )
            });
            let reports_resolution = context.iter().any(|token| {
                matches!(
                    *token,
                    "addressed"
                        | "closed"
                        | "corrected"
                        | "eliminated"
                        | "fixed"
                        | "removed"
                        | "repaired"
                        | "resolved"
                )
            });
            let reports_unresolved_work = context.iter().any(|token| {
                matches!(
                    *token,
                    "open"
                        | "outstanding"
                        | "persist"
                        | "persists"
                        | "remain"
                        | "remaining"
                        | "remains"
                        | "unresolved"
                )
            });

            (reports_discovery && (!reports_resolution || reports_unresolved_work))
                .then_some(severity)
        })
        .max_by_key(|severity| delegation_result_severity_rank(severity))
}

fn delegation_result_severity_rank(severity: &str) -> u8 {
    match severity {
        "Critical" => 4,
        "High" => 3,
        "Medium" => 2,
        "Low" => 1,
        _ => 0,
    }
}

/// Diagnostic classification only: none of these classes creates a finding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DelegationSummarySentenceClass {
    Positive,
    Clean,
    Unresolved,
}

/// CLEAN is a closed whole-sentence grammar, checked before POSITIVE:
/// - own negative/zero items, optionally headed by a reviewer discovery verb
///   and ending in found/remain(s); every joined item owns its negative;
/// - reviewer "did/could not <discovery>" or item "was/were not found";
/// - resolution or discovery-and-resolution head with a complete item list;
///   only the head distributes over that list;
/// - an affirmative resolution suffix covering exactly one complete item;
/// - one item with ", now <resolution>" or ", <resolution> it";
/// - a complete review/item subject followed by "is/are clean";
/// - the two maintained passed-tests/suites-without-errors tally forms.
/// Unknown prefixes, objects, joins and predicates cannot match these forms.
/// A non-clean sentence names its highest attached severity, INCLUDING words
/// in a resolved/negative comma clause. Sentence-separated CLEAN controls do
/// not contribute. This conservative diagnostic behavior is intentional.
fn delegation_result_note_summary(summary: &str) -> (bool, Option<&'static str>) {
    let mut visible = false;
    let mut highest: Option<&'static str> = None;
    for sentence in delegation_result_note_sentences(summary) {
        let owned = delegation_result_note_words(sentence);
        let words = owned.iter().map(String::as_str).collect::<Vec<_>>();
        if delegation_result_classify_summary_sentence(&words)
            == DelegationSummarySentenceClass::Clean
        {
            continue;
        }
        if let Some(severity) = delegation_result_note_sentence_severity(&words) {
            visible = true;
            if highest.is_none_or(|previous| {
                delegation_result_severity_rank(severity)
                    > delegation_result_severity_rank(previous)
            }) {
                highest = Some(severity);
            }
        } else {
            // Original count-clause and adjective guards only ADD unlabelled visibility.
            let (owned, clauses) =
                delegation_result_summary_tokens(sentence, DelegationSummaryReading::ForNote);
            let tokens = owned.iter().map(String::as_str).collect::<Vec<_>>();
            visible |= tokens.iter().enumerate().any(|(anchor, token)| {
                delegation_result_token_is_finding_noun(token)
                    && (anchor.saturating_sub(4)..(anchor + 5).min(tokens.len())).any(|position| {
                        delegation_result_token_counts_findings(
                            &tokens,
                            &clauses,
                            position,
                            anchor,
                            DelegationSummaryReading::ForNote,
                        )
                    })
                    || (delegation_result_token_is_finding_noun(token)
                        && tokens[anchor.saturating_sub(4)..anchor].iter().any(|word| {
                            matches!(*word, "actionable" | "critical" | "high" | "low" | "medium")
                        }))
            });
        }
    }
    (visible, highest)
}

/// Periods inside a version/path are not sentence terminators. In particular,
/// a dot between digits never turns the fractional zero into an item count.
pub(crate) fn delegation_result_note_sentences(summary: &str) -> Vec<&str> {
    let mut sentences = Vec::new();
    let mut start = 0;
    let mut characters = summary.char_indices().peekable();
    while let Some((index, character)) = characters.next() {
        let boundary = matches!(character, '!' | '?')
            || (character == '.'
                && characters
                    .peek()
                    .is_none_or(|(_, next)| next.is_whitespace()));
        if boundary {
            let sentence = summary[start..index].trim();
            if !sentence.is_empty() {
                sentences.push(sentence);
            }
            start = index + character.len_utf8();
        }
    }
    let sentence = summary[start..].trim();
    if !sentence.is_empty() {
        sentences.push(sentence);
    }
    sentences
}

/// Keep explicit list/clause separators and dots between alphanumeric word
/// characters. A hyphen inside "High-severity" only separates its two words.
pub(crate) fn delegation_result_note_words(sentence: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut characters = sentence.chars().peekable();
    while let Some(character) = characters.next() {
        let embedded_dot = character == '.'
            && current
                .as_bytes()
                .last()
                .is_some_and(|last| last.is_ascii_alphanumeric())
            && characters
                .peek()
                .is_some_and(|next| next.is_ascii_alphanumeric());
        if character.is_ascii_alphanumeric() || embedded_dot {
            current.push(character.to_ascii_lowercase());
        } else {
            let severity_compound = matches!(character, '—' | '–')
                && delegation_result_token_severity(&current).is_some()
                && characters
                    .peek()
                    .is_some_and(|next| next.is_ascii_alphabetic());
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            if !severity_compound && matches!(character, ',' | ';' | ':' | '/' | '|' | '—' | '–')
            {
                words.push(character.to_string());
            }
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn delegation_result_note_sentence_severity(words: &[&str]) -> Option<&'static str> {
    words
        .iter()
        .enumerate()
        .filter_map(|(index, word)| {
            let severity = delegation_result_token_severity(word)?;
            let neighbours = [
                index.checked_sub(1).and_then(|i| words.get(i)),
                words.get(index + 1),
            ];
            let attached = neighbours.into_iter().flatten().any(|word| {
                *word == "severity"
                    || delegation_result_note_is_item_noun(word)
                    || delegation_result_token_is_positive_count(word)
                    || matches!(*word, "0" | "zero")
            });
            // Retained punctuation may separate a severity from its label or noun.
            // Only diagnostic attachment bridges it; CLEAN keeps the original words.
            let separated = [
                index
                    .checked_sub(1)
                    .filter(|i| matches!(words[*i], ":" | "—" | "–" | "/" | "|"))
                    .and_then(|_| index.checked_sub(2))
                    .and_then(|i| words.get(i)),
                words
                    .get(index + 1)
                    .filter(|word| matches!(**word, ":" | "—" | "–" | "/" | "|"))
                    .and_then(|_| words.get(index + 2)),
            ];
            let attached_across_separator = separated
                .into_iter()
                .flatten()
                .any(|word| *word == "severity" || delegation_result_note_is_item_noun(word));
            let counted_declaration = index >= 2
                && delegation_result_is_discovery_word(words[index - 2])
                && delegation_result_token_is_positive_count(words[index - 1]);
            (attached || attached_across_separator || counted_declaration).then_some(severity)
        })
        .max_by_key(|severity| delegation_result_severity_rank(severity))
}

pub(crate) fn delegation_result_classify_summary_sentence(
    words: &[&str],
) -> DelegationSummarySentenceClass {
    if delegation_result_note_clean_sentence(words) {
        return DelegationSummarySentenceClass::Clean;
    }
    // A resolution in a non-clean sentence leaves the admission uncertain,
    // including a trailing comma continuation. It never suppresses its note.
    if words
        .iter()
        .any(|word| delegation_result_note_resolution_word(word))
    {
        return DelegationSummarySentenceClass::Unresolved;
    }
    let positive = words
        .split(|word| matches!(*word, "," | ";" | ":" | "—" | "–"))
        .any(|clause| {
            !clause.iter().any(|word| {
                matches!(
                    *word,
                    "no" | "none" | "not" | "never" | "without" | "zero" | "0"
                )
            }) && clause.windows(3).any(|phrase| {
                delegation_result_is_discovery_word(phrase[0])
                    && delegation_result_token_is_positive_count(phrase[1])
                    && delegation_result_token_severity(phrase[2]).is_some()
            })
        });
    if positive {
        DelegationSummarySentenceClass::Positive
    } else {
        DelegationSummarySentenceClass::Unresolved
    }
}

fn delegation_result_note_clean_sentence(words: &[&str]) -> bool {
    if words.is_empty() {
        return false;
    }
    // Known tally controls, not arbitrary prefixes before "without".
    if matches!(words, ["all", count, "tests", "passed", "without", "failures"]
        | ["ran", count, "suites", "without", "errors"]
        if delegation_result_token_is_positive_count(count))
    {
        return true;
    }

    let review = delegation_result_note_review_subject(words);
    let negative_objects = match review {
        ["did" | "could", "not", verb, rest @ ..] | ["not", verb, rest @ ..]
            if delegation_result_is_discovery_word(verb) =>
        {
            Some(rest)
        }
        _ => None,
    };
    if negative_objects.is_some_and(|items| delegation_result_note_item_list(items).is_some()) {
        return true;
    }
    for predicate in [
        &["was", "not", "found"][..],
        &["were", "not", "found"][..],
        &["not", "found"][..],
    ] {
        if words
            .strip_suffix(predicate)
            .is_some_and(|items| delegation_result_note_item_list(items).is_some())
        {
            return true;
        }
    }

    // A discovery head may introduce own-negative items. A fix, a third-party
    // object, or "not without" is not an allowed head.
    let negative_items = if review
        .first()
        .is_some_and(|word| delegation_result_is_discovery_word(word))
    {
        &review[1..]
    } else {
        words
    };
    let mut negative_items = negative_items;
    for predicate in [
        &["were", "found"][..],
        &["was", "found"][..],
        &["found"][..],
        &["remain"][..],
        &["remains"][..],
    ] {
        if let Some(items) = negative_items.strip_suffix(predicate) {
            negative_items = items;
            break;
        }
    }
    if !negative_items.is_empty()
        && negative_items
            .split(|word| matches!(*word, "and" | "or" | "," | ":" | "/" | "|" | "—" | "–"))
            .all(delegation_result_note_negative_item)
    {
        return true;
    }

    // Complete affirmative resolution heads; no search for fix tokens.
    let resolved_items = match review {
        [verb, rest @ ..] if delegation_result_note_resolution_word(verb) => Some(rest),
        [verb, "and", resolution, rest @ ..]
            if delegation_result_is_discovery_word(verb)
                && delegation_result_note_resolution_word(resolution) =>
        {
            Some(rest)
        }
        _ => None,
    };
    if let Some(mut items) = resolved_items {
        for history in [
            &["found", "earlier"][..],
            &["found", "during", "the", "earlier", "review"][..],
            &["from", "earlier", "feedback"][..],
        ] {
            if let Some(subject) = items.strip_suffix(history) {
                items = subject;
                break;
            }
        }
        if delegation_result_note_item_list(items).is_some() {
            return true;
        }
    }
    if let Some(subject) = delegation_result_note_resolution_subject(review) {
        let subject = delegation_result_note_discovery_subject(subject);
        if delegation_result_note_item(subject, false) {
            return true;
        }
    }
    // A short comma continuation resolves exactly one complete item.
    if let Some(comma) = words.iter().position(|word| *word == ",") {
        let subject = delegation_result_note_discovery_subject(&words[..comma]);
        let tail = &words[comma + 1..];
        if delegation_result_note_item(subject, false)
            && (delegation_result_note_resolution_subject(tail) == Some(&[][..])
                || matches!(tail, [verb, "it"] if delegation_result_note_resolution_word(verb)))
        {
            return true;
        }
    }
    if let Some(subject) = words
        .strip_suffix(&["is", "clean"])
        .or_else(|| words.strip_suffix(&["are", "clean"]))
    {
        let review_subject = subject.contains(&"review")
            && subject.iter().all(|word| {
                matches!(*word, "the" | "a" | "review" | "severity")
                    || delegation_result_token_severity(word).is_some()
            });
        return review_subject || delegation_result_note_item_list(subject).is_some();
    }
    false
}

fn delegation_result_note_negative_item(words: &[&str]) -> bool {
    let items = match words {
        ["no" | "zero" | "0", rest @ ..] => {
            if rest.first().is_some_and(|word| {
                matches!(*word, "a" | "an" | "the")
                    || delegation_result_token_is_positive_count(word)
            }) {
                return false;
            }
            rest
        }
        ["without", rest @ ..] => rest,
        ["none", "of", "the", rest @ ..] => rest,
        [severity, "0" | "zero", rest @ ..]
            if delegation_result_token_severity(severity).is_some() =>
        {
            return rest.is_empty()
                || matches!(rest, [noun] if delegation_result_note_is_item_noun(noun));
        }
        _ => return false,
    };
    // "none of the three High issues" is a negative count of its OWN item.
    let items = if words.first() == Some(&"none") {
        items
    } else if items
        .first()
        .is_some_and(|word| delegation_result_token_is_positive_count(word))
    {
        return false;
    } else {
        items
    };
    delegation_result_note_item(items, true)
}

/// An item is a complete optional article/count, severity and item noun.
/// No foreign object, predicate, history or conjunction is consumed here.
fn delegation_result_note_item(words: &[&str], bare_severity: bool) -> bool {
    let mut cursor = 0;
    if words
        .get(cursor)
        .is_some_and(|word| matches!(*word, "even"))
    {
        cursor += 1;
    }
    if words
        .get(cursor)
        .is_some_and(|word| matches!(*word, "a" | "an" | "the" | "any"))
    {
        cursor += 1;
    }
    if words
        .get(cursor)
        .is_some_and(|word| delegation_result_token_is_positive_count(word))
    {
        cursor += 1;
    }
    if words.get(cursor) == Some(&"new") {
        cursor += 1;
    }
    let severity = words
        .get(cursor)
        .is_some_and(|word| delegation_result_token_severity(word).is_some());
    if severity {
        cursor += 1;
        if words.get(cursor) == Some(&"severity") {
            cursor += 1;
        }
    }
    let noun = words
        .get(cursor)
        .is_some_and(|word| delegation_result_note_is_item_noun(word));
    if noun {
        let risk = matches!(words[cursor], "risk" | "risks");
        cursor += 1;
        if risk
            && words
                .get(cursor)
                .is_some_and(|word| matches!(*word, "area" | "areas"))
        {
            cursor += 1;
        }
    }
    cursor == words.len() && (noun || (bare_severity && severity))
}

fn delegation_result_note_item_list(words: &[&str]) -> Option<usize> {
    if words.is_empty() {
        return None;
    }
    let mut count = 0;
    for item in words.split(|word| matches!(*word, "and" | "or" | ",")) {
        if !delegation_result_note_item(item, false) {
            return None;
        }
        count += 1;
    }
    Some(count)
}

fn delegation_result_note_is_item_noun(word: &str) -> bool {
    delegation_result_token_is_finding_noun(word)
        || matches!(word, "condition" | "conditions" | "fault" | "faults")
}

fn delegation_result_note_discovery_subject<'a, 'b>(words: &'a [&'b str]) -> &'a [&'b str] {
    if words
        .first()
        .is_some_and(|word| delegation_result_is_discovery_word(word))
    {
        &words[1..]
    } else {
        words
    }
}

fn delegation_result_note_review_subject<'a, 'b>(words: &'a [&'b str]) -> &'a [&'b str] {
    match words {
        ["i" | "we" | "review", rest @ ..] | ["the", "review", rest @ ..] => rest,
        _ => words,
    }
}

fn delegation_result_note_resolution_word(word: &str) -> bool {
    matches!(
        word,
        "addressed"
            | "closed"
            | "corrected"
            | "eliminated"
            | "fixed"
            | "removed"
            | "repaired"
            | "resolved"
    )
}

/// At least one affirmative marker, never a bare participle or polarity search.
fn delegation_result_note_resolution_subject<'a, 'b>(
    words: &'a [&'b str],
) -> Option<&'a [&'b str]> {
    let (last, mut subject) = words.split_last()?;
    if !delegation_result_note_resolution_word(last) {
        return None;
    }
    let before_markers = subject.len();
    while subject.last().is_some_and(|word| {
        matches!(
            *word,
            "is" | "are" | "was" | "were" | "has" | "have" | "been" | "now" | "since"
        )
    }) {
        subject = &subject[..subject.len() - 1];
    }
    (subject.len() < before_markers).then_some(subject)
}

fn delegation_result_is_discovery_word(token: &str) -> bool {
    matches!(
        token,
        "detect"
            | "detected"
            | "discover"
            | "discovered"
            | "find"
            | "found"
            | "flag"
            | "flagged"
            | "identify"
            | "identified"
            | "report"
            | "reported"
            | "uncover"
            | "uncovered"
    )
}

pub(crate) fn delegation_result_token_severity(token: &str) -> Option<&'static str> {
    match token {
        "critical" => Some("Critical"),
        "high" => Some("High"),
        "medium" => Some("Medium"),
        "low" => Some("Low"),
        _ => None,
    }
}

pub(crate) fn delegation_result_token_is_finding_noun(token: &str) -> bool {
    matches!(
        token,
        "bug"
            | "bugs"
            | "defect"
            | "defects"
            | "error"
            | "errors"
            | "failure"
            | "failures"
            | "finding"
            | "findings"
            | "flaw"
            | "flaws"
            | "gap"
            | "gaps"
            | "issue"
            | "issues"
            | "problem"
            | "problems"
            | "race"
            | "races"
            | "regression"
            | "regressions"
            | "risk"
            | "risks"
    )
}

/// The most characters of the summary the inconsistency note repeats.
const DELEGATION_CONTRADICTION_NOTE_SUMMARY_CHARS: usize = 300;

/// The non-actionable note for a packet whose Findings section says None while
/// its summary appears to report findings. It names any severity the summary
/// declares (the highest qualifying one) and repeats the start of the summary,
/// but records no finding.
fn delegation_result_summary_contradiction_note(summary: &str) -> String {
    let declared = delegation_result_note_summary(summary)
        .1
        .map(|severity| format!(" (declared severity: {severity})"))
        .unwrap_or_default();
    let compact = compact_delegation_result_summary(summary);
    let excerpt = match compact
        .char_indices()
        .nth(DELEGATION_CONTRADICTION_NOTE_SUMMARY_CHARS)
    {
        Some((cut, _)) => format!("{}…", &compact[..cut]),
        None => compact,
    };
    format!(
        "Inconsistent result packet: the summary appears to report findings{declared}, but the Findings section says None, so no finding was recorded from the summary. Read the full output. Summary: {excerpt}"
    )
}

/// Whether the token at `position` is a positive number that counts the
/// finding noun or severity word at `anchor`. Read `AsBefore`, any positive
/// number does, as before the clause rule. Read `ForNote`, the number must sit
/// in the same clause as the anchor, so a result tally in its own clause
/// ("3906 tests passed, 0 failures") or an evaluator's "Criterion 2: pass."
/// before "The regression test" is not read as findings, while "one ignored
/// security issue" and "Issues found: 2" still are; and a number that labels a
/// step ("Step 3", "line 308", including the second bound of "lines 10-20")
/// counts something else.
pub(crate) fn delegation_result_token_counts_findings(
    tokens: &[&str],
    clauses: &[usize],
    position: usize,
    anchor: usize,
    reading: DelegationSummaryReading,
) -> bool {
    if !tokens
        .get(position)
        .is_some_and(|token| delegation_result_token_is_positive_count(token))
    {
        return false;
    }
    if reading == DelegationSummaryReading::AsBefore {
        return true;
    }
    if clauses.get(position) != clauses.get(anchor) {
        return false;
    }
    // Walk back over a numeric range ("10 20" from "10-20") to its label.
    let mut label_index = position.checked_sub(1);
    while let Some(index) = label_index {
        let numeric = tokens
            .get(index)
            .is_some_and(|token| token.parse::<usize>().is_ok());
        if !numeric || clauses.get(index) != clauses.get(position) {
            break;
        }
        label_index = index.checked_sub(1);
    }
    let labels_a_step = label_index
        .and_then(|previous| tokens.get(previous))
        .is_some_and(|previous| {
            matches!(
                *previous,
                "attempt"
                    | "batch"
                    | "criteria"
                    | "criterion"
                    | "cut"
                    | "item"
                    | "items"
                    | "line"
                    | "lines"
                    | "part"
                    | "phase"
                    | "revision"
                    | "round"
                    | "section"
                    | "stage"
                    | "stages"
                    | "step"
                    | "steps"
            )
        });
    !labels_a_step
}

pub(crate) fn delegation_result_token_is_positive_count(token: &str) -> bool {
    matches!(
        token,
        "one" | "two" | "three" | "four" | "five" | "six" | "seven" | "eight" | "nine" | "ten"
    ) || token.parse::<usize>().is_ok_and(|count| count > 0)
}

pub(crate) fn synthesize_delegation_result_from_assistant_output(
    text: &str,
) -> Option<ParsedDelegationResult> {
    let summary = non_empty_trimmed(text)?;
    if is_delegation_stop_marker(&summary) {
        return None;
    }
    // In the plain-output fallback, an idle child that produced any non-stop
    // assistant text completed its turn. Preserve that output as a completed
    // degraded result even when the text describes a soft failure.
    let (findings, incomplete) = parse_delegation_review_findings_impl(&summary, false);
    Some(ParsedDelegationResult {
        status: DelegationStatus::Completed,
        findings_incomplete: incomplete || findings.is_empty(),
        findings,
        files_inspected: Vec::new(),
        summary: compact_delegation_result_summary(&summary),
        notes: Vec::new(),
    })
}

pub(crate) fn is_delegation_stop_marker(text: &str) -> bool {
    text.trim() == SESSION_STOPPED_BY_USER_MESSAGE
}

fn delegation_result_section_heading(cleaned: &str) -> Option<DelegationResultSection> {
    // Accept both the compact packet contract (`Summary:`) and the Markdown
    // headings reviewers actually emit (`### Summary`, `## Findings:`, or
    // `### Findings: Code Review — 2026-08-02`). A prose line ending in a
    // colon is still only a section when its complete label is known.
    let is_markdown_heading = cleaned.starts_with('#');
    if !is_markdown_heading && !cleaned.ends_with(':') {
        return None;
    }
    let label = delegation_review_section_label(cleaned)?;
    let section_label = delegation_review_section_prefix(&label);
    match section_label {
        "summary" => Some(DelegationResultSection::Summary),
        "findings" => Some(DelegationResultSection::Findings),
        "notes" => Some(DelegationResultSection::Notes),
        "files inspected" => Some(DelegationResultSection::FilesInspected),
        "commands run" => Some(DelegationResultSection::Ignored),
        _ if is_decorated_code_review_heading(section_label) => {
            Some(DelegationResultSection::Ignored)
        }
        _ => None,
    }
}

fn is_decorated_code_review_heading(label: &str) -> bool {
    let Some(suffix) = label.strip_prefix("code review") else {
        return false;
    };
    let suffix = suffix.trim_start();
    suffix.is_empty()
        || matches!(
            suffix.chars().next(),
            Some(':' | '-' | '\u{2013}' | '\u{2014}')
        )
}

fn parse_delegation_note_line(line: &str) -> Option<String> {
    let text = normalize_delegation_result_list_item(line);
    if text.is_empty() || is_delegation_no_findings_marker(text) {
        return None;
    }
    Some(text.to_owned())
}

fn parse_delegation_inspected_path(line: &str) -> Option<String> {
    let text = normalize_delegation_result_list_item(line);
    let path = if let Some(path) = text.strip_prefix('`').and_then(|s| s.strip_suffix('`')) {
        path
    } else if let Some((_, target)) = parse_markdown_link_location(text) {
        target
    } else {
        if text.chars().any(char::is_whitespace) {
            return None;
        }
        text
    };
    if path.is_empty()
        || !(path.contains('/') || path.contains('\\') || path.contains('.'))
        || is_delegation_no_findings_marker(path)
    {
        return None;
    }
    Some(path.to_owned())
}

fn parse_delegation_finding_line(line: &str) -> Option<DelegationFinding> {
    let text = normalize_delegation_result_list_item(line);
    if text.is_empty() || is_delegation_no_findings_marker(text) {
        return None;
    }
    let (head, message) = text.split_once(" - ")?;
    let head = head.trim();
    let message = message.trim();
    if head.is_empty() || message.is_empty() {
        return None;
    }
    let (severity, location) = parse_delegation_finding_head(head);
    if !is_delegation_review_severity(severity) {
        return None;
    }
    let (file, line) = parse_delegation_finding_location(location);
    Some(DelegationFinding {
        severity: severity.to_owned(),
        file,
        line,
        message: message.to_owned(),
    })
}

fn delegation_result_findings_explicitly_empty(lines: &[&str]) -> bool {
    let mut saw_empty_marker = false;
    for line in lines {
        let text = normalize_delegation_result_list_item(line);
        if text.is_empty() {
            continue;
        }
        if !is_delegation_no_findings_marker(text) {
            return false;
        }
        saw_empty_marker = true;
    }
    saw_empty_marker
}

fn delegation_finding_refers_to_prior_sections(finding: &DelegationFinding) -> bool {
    delegation_message_is_prior_section_reference(&finding.message)
}

fn delegation_finding_lines_refer_to_prior_sections(lines: &[&str]) -> bool {
    lines.iter().any(|line| {
        let text = normalize_delegation_result_list_item(line);
        let message = text
            .split_once(" - ")
            .map(|(_, message)| message)
            .unwrap_or(text);
        delegation_message_is_prior_section_reference(message)
    })
}

fn delegation_message_is_prior_section_reference(message: &str) -> bool {
    let message = message.trim().to_ascii_lowercase();
    [
        "see the actionable",
        "see actionable",
        "see the informational",
        "see informational",
        "see the sections above",
        "see sections above",
        "actionable and informational sections above",
    ]
    .iter()
    .any(|prefix| message.starts_with(prefix))
}

#[cfg(test)]
pub(crate) fn parse_delegation_review_findings(text: &str) -> Vec<DelegationFinding> {
    parse_delegation_review_findings_impl(text, false).0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FindingsSectionTransition {
    Enter,
    SeveritySubheading,
    ExitKnownSection { informational: bool },
    ExitOtherHeading,
}

fn markdown_heading_level(cleaned: &str) -> Option<usize> {
    let level = cleaned.bytes().take_while(|&byte| byte == b'#').count();
    (level > 0).then_some(level)
}

fn heading_mentions_delegation_review_severity(heading_body: &str) -> bool {
    heading_body
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(is_delegation_review_severity)
}

fn strip_paired_bold(token: &str) -> &str {
    token
        .strip_prefix("**")
        .and_then(|inner| inner.strip_suffix("**"))
        .unwrap_or(token)
}

fn is_delegation_review_severity_grouping_heading(heading_body: &str) -> bool {
    let cleaned = strip_paired_bold(heading_body.trim().trim_end_matches(':').trim())
        .trim_end_matches(':')
        .trim();
    let mut parts = cleaned.split_whitespace();
    let (Some(first), Some(second), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let first = strip_paired_bold(first);
    let second = strip_paired_bold(second);
    is_delegation_review_severity(first)
        && matches!(
            second.to_ascii_lowercase().as_str(),
            "severity" | "priority" | "findings" | "issues"
        )
}

const SEVERITY_PREFIX_SEPARATORS: [&str; 7] = [" · ", " — ", " – ", " - ", ": ", ":** ", ".** "];

fn strip_severity_prefix_separator(text: &str) -> Option<&str> {
    SEVERITY_PREFIX_SEPARATORS
        .iter()
        .find_map(|separator| text.strip_prefix(separator))
}

fn is_explicit_zero_finding_value(value: &str) -> bool {
    let trimmed = value
        .trim()
        .trim_matches(|ch: char| matches!(ch, '*' | '`' | '.'))
        .trim();
    [
        "none",
        "no findings",
        "no issues found",
        "0",
        "0 findings",
        "0 finding",
        "0 issues",
        "0 issue",
        "0 items",
        "0 item",
    ]
    .iter()
    .any(|marker| trimmed.eq_ignore_ascii_case(marker))
}

fn strip_optional_severity_prefix(text: &str) -> &str {
    let trimmed = text.trim();
    let without_bold = trimmed.strip_prefix("**").unwrap_or(trimmed);
    if without_bold
        .get(.."severity".len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("severity"))
    {
        let rest = &without_bold["severity".len()..];
        let rest = rest
            .strip_prefix(":**")
            .or_else(|| rest.strip_prefix("**:"))
            .or_else(|| rest.strip_prefix(':'));
        if let Some(after_colon) = rest {
            return after_colon.trim_start();
        }
    }
    trimmed
}

fn is_unambiguous_severity_prefixed_text(text: &str) -> bool {
    let text = strip_optional_severity_prefix(text);
    let bold_wrapped = text.starts_with("**");
    let trimmed = text.trim_start_matches("**");
    let bracketed = trimmed.starts_with('[');
    let stripped = trimmed.trim_start_matches('[').trim_start();
    let Some(sev_end) = stripped.find(|ch: char| !ch.is_ascii_alphabetic()) else {
        return false;
    };
    let severity = &stripped[..sev_end];
    if !is_delegation_review_severity(severity) || severity.eq_ignore_ascii_case("note") {
        return false;
    }
    let after_severity = &stripped[sev_end..];
    let (rest, wrapped_with_badge) = if bracketed {
        let Some(after_bracket) = after_severity.strip_prefix(']') else {
            return false;
        };
        (after_bracket.trim_start_matches("**"), true)
    } else if bold_wrapped && let Some(after_bold) = after_severity.strip_prefix("**") {
        (after_bold, true)
    } else {
        (after_severity, false)
    };
    if let Some(tail) = strip_severity_prefix_separator(rest) {
        return !tail.trim().is_empty() && !is_explicit_zero_finding_value(tail);
    }
    if let Some(after_ws) = rest.strip_prefix(char::is_whitespace) {
        let after_ws = after_ws.trim_start();
        let word_end = after_ws
            .find(|ch: char| !ch.is_ascii_alphabetic())
            .unwrap_or(after_ws.len());
        let word = &after_ws[..word_end];
        if word.eq_ignore_ascii_case("severity") || word.eq_ignore_ascii_case("priority") {
            let after_qualifier = after_ws[word_end..].trim_start_matches("**");
            if let Some(tail) = strip_severity_prefix_separator(after_qualifier) {
                return !tail.trim().is_empty() && !is_explicit_zero_finding_value(tail);
            }
            if after_qualifier.trim().is_empty() {
                return false;
            }
        }
    }
    wrapped_with_badge
        && rest.starts_with(char::is_whitespace)
        && !rest.trim().is_empty()
        && !is_explicit_zero_finding_value(rest)
}

fn is_unambiguous_severity_heading(heading_body: &str) -> bool {
    parse_delegation_review_actionable_finding_line(heading_body).is_some()
        || is_unambiguous_compact_finding_line(heading_body)
        || is_unambiguous_severity_prefixed_text(heading_body)
}

fn delegation_review_section_inline_tail(cleaned: &str) -> Option<&str> {
    let mut heading = cleaned.trim();
    if heading.starts_with('#') {
        heading = heading.trim_start_matches('#').trim();
    }
    heading = heading.strip_suffix(':').unwrap_or(heading).trim();
    if let Some(inner) = heading
        .strip_prefix("**")
        .and_then(|value| value.strip_suffix("**"))
    {
        heading = inner.trim();
    }
    let (_, tail) = heading.split_once(':')?;
    let tail = tail.trim().trim_end_matches(':').trim();
    (!tail.is_empty()).then_some(tail)
}

fn parse_delegation_review_findings_impl(
    text: &str,
    allow_compact_packet_lines: bool,
) -> (Vec<DelegationFinding>, bool) {
    let mut findings = Vec::new();
    let mut incomplete = false;
    let mut in_findings = false;
    let mut in_informational = false;
    let mut findings_heading_level: Option<usize> = None;
    for line in text.lines() {
        let cleaned = line.trim();
        if let Some(transition) = delegation_review_findings_section_heading(cleaned) {
            match transition {
                FindingsSectionTransition::Enter => {
                    if let Some(tail) = delegation_review_section_inline_tail(cleaned) {
                        let tail_unwrapped = strip_paired_bold(tail);
                        let tail_lower = tail_unwrapped.to_ascii_lowercase();
                        let is_clean_code_review = is_decorated_code_review_heading(&tail_lower)
                            && !heading_mentions_delegation_review_severity(tail_unwrapped);
                        let is_clean_empty = is_delegation_no_findings_marker(tail_unwrapped)
                            || is_explicit_zero_finding_value(tail_unwrapped);
                        if !is_clean_code_review && !is_clean_empty {
                            incomplete = true;
                        }
                    }
                    in_findings = true;
                    in_informational = false;
                    findings_heading_level = markdown_heading_level(cleaned);
                }
                FindingsSectionTransition::SeveritySubheading => {}
                FindingsSectionTransition::ExitKnownSection { informational } => {
                    in_findings = false;
                    in_informational = informational;
                    findings_heading_level = None;
                }
                FindingsSectionTransition::ExitOtherHeading => {
                    let heading_body = cleaned.trim_start_matches('#').trim();
                    let is_nested_findings_subsection = in_findings
                        && findings_heading_level.is_some_and(|parent_level| {
                            markdown_heading_level(cleaned)
                                .is_some_and(|level| level > parent_level)
                        });
                    if is_nested_findings_subsection {
                        // A nested heading inside `Findings` may carry a finding
                        // headline (e.g. `#### High · ...` or `#### [High]: ...`)
                        // rather than a pure grouping subheading like
                        // `#### Input validation` or `#### High Severity`. Mark
                        // the packet incomplete whenever a non-grouping nested
                        // heading mentions a severity token so it is never
                        // silently discarded.
                        if heading_mentions_delegation_review_severity(heading_body)
                            && !is_delegation_review_severity_grouping_heading(heading_body)
                        {
                            incomplete = true;
                        }
                    } else {
                        if in_findings {
                            incomplete |= allow_compact_packet_lines
                                || heading_mentions_delegation_review_severity(heading_body);
                        } else if !in_informational && is_unambiguous_severity_heading(heading_body)
                        {
                            incomplete = true;
                        }
                        in_findings = false;
                        in_informational = false;
                        findings_heading_level = None;
                    }
                }
            }
            continue;
        }
        if cleaned.is_empty()
            || is_delegation_no_findings_marker(normalize_delegation_result_list_item(line))
        {
            continue;
        }
        if !in_findings {
            if !in_informational
                && (parse_delegation_review_actionable_finding_line(cleaned).is_some()
                    || parse_delegation_review_actionable_table_row(cleaned).is_some()
                    || is_unambiguous_compact_finding_line(cleaned))
            {
                incomplete = true;
            }
            continue;
        }
        if line.chars().next().is_some_and(char::is_whitespace) {
            incomplete = true;
            continue;
        }
        let finding = parse_delegation_review_actionable_finding_line(line)
            .or_else(|| parse_delegation_review_actionable_table_row(line))
            .or_else(|| {
                allow_compact_packet_lines
                    .then(|| parse_delegation_review_compact_finding_line(line))
                    .flatten()
            });
        if let Some(finding) = finding {
            findings.push(finding);
        } else {
            incomplete = true;
        }
    }
    incomplete |= dedupe_and_bound_delegation_findings(&mut findings);
    (findings, incomplete)
}

fn parse_delegation_review_compact_finding_line(line: &str) -> Option<DelegationFinding> {
    let text = normalize_delegation_result_list_item(line);
    if text.is_empty() || text.starts_with('#') || text.starts_with('|') {
        return None;
    }
    parse_delegation_finding_line(line)
}

fn is_valid_compact_finding_head(head: &str) -> bool {
    let (severity, location) = if let Some((sev, loc)) = head.split_once(char::is_whitespace) {
        let unwrapped = loc
            .trim()
            .strip_prefix('(')
            .and_then(|inner| inner.strip_suffix(')'))
            .map(str::trim)
            .unwrap_or_else(|| loc.trim());
        if is_delegation_review_severity(sev.trim())
            && unwrapped
                .strip_prefix('`')
                .and_then(|s| s.strip_suffix('`'))
                .is_some_and(|inner| !inner.is_empty() && !inner.contains('`'))
        {
            (sev.trim(), unwrapped)
        } else {
            parse_delegation_finding_head(head)
        }
    } else {
        parse_delegation_finding_head(head)
    };
    if !is_delegation_review_severity(severity) {
        return false;
    }
    let location = location
        .strip_prefix('(')
        .and_then(|inner| inner.strip_suffix(')'))
        .map(str::trim)
        .unwrap_or(location);
    let backticked_inner = location
        .strip_prefix('`')
        .and_then(|s| s.strip_suffix('`'))
        .filter(|inner| !inner.is_empty() && !inner.contains('`'));
    // Outside `Findings:`, require either a non-Note bare severity head
    // (`High - ...` / `High: ...`), a file/line or filename location
    // (`High src/wire.rs:42 - ...`, `High (src/wire.rs:42): ...`,
    // `High `src/Integration Tests.rs` - ...`, `High `Cargo.toml` - ...`),
    // or `line N` so ordinary prose like `Low risk - narrow change.`,
    // `Low compatibility risk on Windows/macOS for this change - ...`, or
    // `- Note - only the parser changed.` is not misclassified.
    (location.is_empty() && !severity.eq_ignore_ascii_case("note"))
        || backticked_inner.is_some_and(|inner| {
            looks_like_delegation_finding_location(location)
                || looks_like_filename_location(inner, true)
        })
        || (!location.chars().any(char::is_whitespace)
            && (looks_like_delegation_finding_location(location)
                || looks_like_filename_location(location, false)))
        || location
            .strip_prefix("line ")
            .is_some_and(|n| looks_like_delegation_line_spec(n.trim()))
}

enum CompactSeparatorScan {
    Matched,
    ExplicitZero,
    NoMatch { saw_wrapper: bool },
}

fn scan_compact_finding_separators(text: &str, group_wrappers: bool) -> CompactSeparatorScan {
    // Single left-to-right scan tracking optional backtick/paren wrapper spans
    // and outside token count. Every valid `head` has at most the severity
    // token plus one location token (possibly backtick-quoted or parenthesized
    // with spaces) or `line N` (two tokens), so scanning stops as soon as a
    // fourth token starts outside active wrappers.
    let mut in_backticks = false;
    let mut in_parens = false;
    let mut in_token = false;
    let mut saw_wrapper = false;
    let mut outside_tokens = 0usize;
    for (index, ch) in text.char_indices() {
        if group_wrappers && ch == '`' {
            saw_wrapper = true;
            if !in_backticks && !in_parens && !in_token {
                outside_tokens += 1;
                if outside_tokens > 3 {
                    break;
                }
                in_token = true;
            }
            in_backticks = !in_backticks;
            continue;
        }
        if in_backticks {
            continue;
        }
        if in_parens {
            if ch == ')' {
                in_parens = false;
            }
            continue;
        }
        if group_wrappers && ch == '(' && outside_tokens == 1 && !in_token {
            saw_wrapper = true;
            outside_tokens += 1;
            in_token = true;
            in_parens = true;
            continue;
        }
        let tail = &text[index..];
        if let Some(message) = [" - ", " — ", " – ", " · ", ": "]
            .iter()
            .find_map(|separator| tail.strip_prefix(separator))
        {
            let head = text[..index].trim();
            let message = message.trim();
            if !head.is_empty() && !message.is_empty() && is_valid_compact_finding_head(head) {
                if is_explicit_zero_finding_value(message) {
                    return CompactSeparatorScan::ExplicitZero;
                }
                return CompactSeparatorScan::Matched;
            }
        }
        if ch.is_whitespace() {
            in_token = false;
        } else if !in_token {
            outside_tokens += 1;
            if outside_tokens > 3 {
                break;
            }
            in_token = true;
        }
    }
    CompactSeparatorScan::NoMatch { saw_wrapper }
}

fn is_unambiguous_compact_finding_line(line: &str) -> bool {
    let text = normalize_delegation_result_list_item(line);
    if text.is_empty()
        || text.starts_with('#')
        || text.starts_with('|')
        || is_delegation_no_findings_marker(text)
    {
        return false;
    }
    if is_unambiguous_severity_prefixed_text(text) {
        return true;
    }
    let Some((first_word, _)) = text.split_once(char::is_whitespace) else {
        return false;
    };
    if !is_delegation_review_severity(first_word) {
        return false;
    }
    match scan_compact_finding_separators(text, true) {
        CompactSeparatorScan::Matched => true,
        CompactSeparatorScan::ExplicitZero => false,
        CompactSeparatorScan::NoMatch { saw_wrapper: true } => matches!(
            scan_compact_finding_separators(text, false),
            CompactSeparatorScan::Matched
        ),
        CompactSeparatorScan::NoMatch { saw_wrapper: false } => false,
    }
}

fn dedupe_and_bound_delegation_findings(findings: &mut Vec<DelegationFinding>) -> bool {
    let original_count = findings.len();
    let mut seen = std::collections::HashSet::new();
    findings.retain(|finding| {
        seen.insert((
            finding.severity.clone(),
            finding.file.clone(),
            finding.line,
            finding.message.clone(),
        ))
    });
    findings.truncate(MAX_DELEGATION_RESULT_FINDINGS);
    findings.len() != original_count
}

fn delegation_review_findings_section_heading(cleaned: &str) -> Option<FindingsSectionTransition> {
    // Reviewer prose has several section styles. Only Actionable/Findings
    // sections (and nested subsections under a Markdown Findings heading)
    // emit structured findings; known non-finding labels and sibling/outer
    // markdown headings reset capture so summaries/notes do not leak in.
    let label = delegation_review_section_label(cleaned)?;
    match label.as_str() {
        "actionable" | "findings" => Some(FindingsSectionTransition::Enter),
        "informational" => Some(FindingsSectionTransition::ExitKnownSection {
            informational: true,
        }),
        "changed files" | "changes reviewed" | "commands run" | "files inspected" | "notes"
        | "reviewer summaries" | "summary" | "verification" => {
            Some(FindingsSectionTransition::ExitKnownSection {
                informational: false,
            })
        }
        _ if delegation_review_section_prefix(&label) == "findings" => {
            Some(FindingsSectionTransition::Enter)
        }
        _ if is_decorated_code_review_heading(&label) => {
            Some(FindingsSectionTransition::ExitKnownSection {
                informational: false,
            })
        }
        // Severity headings refine the current Actionable/Informational
        // section; they must not independently switch capture on or off.
        _ if is_delegation_review_severity(&label) => {
            Some(FindingsSectionTransition::SeveritySubheading)
        }
        _ if cleaned.starts_with('#') => Some(FindingsSectionTransition::ExitOtherHeading),
        _ => None,
    }
}

fn delegation_review_section_prefix(label: &str) -> &str {
    label
        .split_once(':')
        .map(|(prefix, _)| prefix.trim())
        .unwrap_or(label)
}

fn delegation_review_section_label(cleaned: &str) -> Option<String> {
    let mut label = cleaned.trim();
    if label.starts_with('#') {
        label = label.trim_start_matches('#').trim();
    }
    if let Some(inner) = label
        .strip_prefix("**")
        .and_then(|value| value.strip_suffix("**"))
    {
        label = inner.trim();
    }
    label = label.strip_suffix(':').unwrap_or(label).trim();
    if label.is_empty() {
        return None;
    }
    Some(label.to_ascii_lowercase())
}

fn parse_delegation_review_actionable_finding_line(line: &str) -> Option<DelegationFinding> {
    let text = normalize_delegation_result_list_item(line);
    if text.is_empty() || is_delegation_no_findings_marker(text) {
        return None;
    }
    // Ordinary explorers also put severity and title inside one bold span,
    // without a source location: `1. **Medium — Title.** Details.`
    if let Some((headline, details)) = text.strip_prefix("**").and_then(|s| s.split_once("**"))
        && let Some((severity, title)) = headline
            .split_once(" · ")
            .filter(|(severity, title)| {
                is_delegation_review_severity(severity) && !title.trim().is_empty()
            })
            .or_else(|| split_delegation_review_location_and_message(headline))
        && is_delegation_review_severity(severity)
    {
        let details = details.trim();
        let (file, line) = leading_delegation_review_location(details).unwrap_or((None, None));
        return Some(DelegationFinding {
            severity: severity.trim().to_owned(),
            file,
            line,
            message: if details.is_empty() {
                title.trim().to_owned()
            } else {
                format!("{} {details}", title.trim())
            },
        });
    }
    let (severity, rest) = parse_delegation_review_severity(text)?;
    if let Some((headline, details)) = split_delegation_review_bold_headline(rest) {
        let (file, line) = leading_delegation_review_location(details).unwrap_or((None, None));
        return Some(DelegationFinding {
            severity: severity.to_owned(),
            file,
            line,
            message: format!("{headline} — {details}"),
        });
    }
    let (location, message) = split_delegation_review_location_and_message(rest)?;
    let (file, line) = parse_delegation_review_location(location);
    Some(DelegationFinding {
        severity: severity.to_owned(),
        file,
        line,
        message: message.to_owned(),
    })
}

fn parse_delegation_review_severity(text: &str) -> Option<(&str, &str)> {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix("**[") {
        let (severity, rest) = rest.split_once(']')?;
        if !is_delegation_review_severity(severity) {
            return None;
        }
        let rest = rest.trim();
        let rest = rest.strip_prefix("**").unwrap_or(rest).trim();
        return Some((severity.trim(), rest));
    }
    if let Some(rest) = text.strip_prefix("**") {
        let (severity, rest) = rest.split_once("**")?;
        if !is_delegation_review_severity(severity) {
            return None;
        }
        return Some((severity.trim(), rest.trim()));
    }
    if let Some(rest) = text.strip_prefix('[') {
        let (severity, rest) = rest.split_once(']')?;
        if !is_delegation_review_severity(severity) {
            return None;
        }
        return Some((severity.trim(), rest.trim()));
    }
    None
}

fn is_delegation_review_severity(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "critical" | "high" | "medium" | "low" | "note"
    )
}

fn split_delegation_review_bold_headline(text: &str) -> Option<(&str, &str)> {
    ["** — ", "** - ", "** – "]
        .iter()
        .find_map(|separator| text.split_once(separator))
        .map(|(headline, details)| (headline.trim(), details.trim()))
        .filter(|(headline, details)| !headline.is_empty() && !details.is_empty())
}

fn leading_delegation_review_location(text: &str) -> Option<(Option<String>, Option<u32>)> {
    let text = text.trim();
    if text.starts_with('[') {
        return Some(parse_delegation_review_location(text));
    }
    let rest = text.strip_prefix('`')?;
    let end = rest.find('`')?;
    Some(parse_delegation_review_location(&rest[..end]))
}

fn parse_delegation_review_actionable_table_row(line: &str) -> Option<DelegationFinding> {
    let line = line.trim();
    let row = line.strip_prefix('|')?.strip_suffix('|')?;
    let cells = row.split('|').map(str::trim).collect::<Vec<_>>();
    if cells.len() < 3 {
        return None;
    }
    let severity = cells[0]
        .trim_matches(|ch| matches!(ch, '*' | '`' | '[' | ']'))
        .trim();
    if !is_delegation_review_severity(severity) {
        return None;
    }
    let location = cells[1];
    let message = cells[2..].join(" | ");
    if location.is_empty() || message.trim().is_empty() {
        return None;
    }
    let (file, line) = parse_delegation_review_location(location);
    Some(DelegationFinding {
        severity: severity.to_owned(),
        file,
        line,
        message: message.trim().to_owned(),
    })
}

fn split_delegation_review_location_and_message(text: &str) -> Option<(&str, &str)> {
    [" — ", " - ", " – "]
        .iter()
        .find_map(|separator| text.split_once(separator))
        .map(|(location, message)| (location.trim(), message.trim()))
        .filter(|(location, message)| !location.is_empty() && !message.is_empty())
}

fn parse_delegation_review_location(location: &str) -> (Option<String>, Option<u32>) {
    let location = location.trim();
    if let Some((label, target)) = parse_markdown_link_location(location) {
        let parsed_label = parse_delegation_finding_location(label);
        let parsed_target = parse_delegation_finding_location(target);
        if parsed_label.0.is_some() && parsed_label.1.is_some() {
            return parsed_label;
        }
        if parsed_label.0.is_some() && parsed_target.1.is_some() {
            return (parsed_label.0, parsed_target.1);
        }
        if parsed_label.0.is_some() {
            return parsed_label;
        }
        return parsed_target;
    }
    parse_delegation_finding_location(location)
}

fn parse_markdown_link_location(location: &str) -> Option<(&str, &str)> {
    let location = location.trim();
    let label_end = location.strip_prefix('[')?.find("](")?;
    let label = &location[1..1 + label_end];
    let target_start = 1 + label_end + 2;
    let target_end = location[target_start..].find(')')? + target_start;
    Some((label, &location[target_start..target_end]))
}

fn parse_delegation_finding_head(head: &str) -> (&str, &str) {
    let head = head.trim();
    if let Some((severity, location)) = head.rsplit_once(char::is_whitespace) {
        if !severity.trim().is_empty() && looks_like_delegation_finding_location(location) {
            return (severity.trim(), location.trim());
        }
    }
    head.split_once(char::is_whitespace)
        .map(|(severity, location)| (severity.trim(), location.trim()))
        .unwrap_or((head, ""))
}

fn looks_like_delegation_finding_location(location: &str) -> bool {
    let location = location.trim().trim_matches('`');
    if location.is_empty() {
        return false;
    }
    if location.contains('/') || location.contains('\\') {
        return true;
    }
    location.rsplit_once(':').is_some_and(|(file, line)| {
        !file.trim().is_empty() && looks_like_delegation_line_spec(line.trim())
    })
}

fn looks_like_delegation_line_spec(spec: &str) -> bool {
    if spec.parse::<u32>().is_ok() {
        return true;
    }
    spec.split_once('-')
        .is_some_and(|(start, end)| start.parse::<u32>().is_ok() && end.parse::<u32>().is_ok())
}

fn looks_like_filename_location(inner: &str, quoted: bool) -> bool {
    let inner = inner.trim();
    if inner.is_empty() || inner.chars().any(char::is_control) {
        return false;
    }
    if quoted
        && !inner.chars().any(char::is_whitespace)
        && !inner.ends_with('.')
        && inner
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '.')
        && inner.chars().any(|c| c.is_ascii_alphabetic())
        && inner
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return true;
    }
    let Some((stem, ext)) = inner.rsplit_once('.') else {
        return false;
    };
    if stem.contains(':') || stem.ends_with(char::is_whitespace) || ext.is_empty() {
        return false;
    }
    if stem.is_empty() {
        // Dotfiles like `.gitignore` or `.git-blame-ignore-revs` have no extension length cap.
        return !ext.chars().any(char::is_whitespace)
            && ext
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric())
            && ext.chars().any(|c| c.is_ascii_alphabetic())
            && ext
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    }
    ext.len() <= 16
        && ext
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && ext.chars().any(|c| c.is_ascii_alphabetic())
        && ext
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

fn parse_delegation_finding_location(location: &str) -> (Option<String>, Option<u32>) {
    let location = location.trim().trim_matches('`');
    if location.is_empty() {
        return (None, None);
    }
    if let Some((file, line)) = location.rsplit_once(':') {
        let file = file.trim().trim_matches('`');
        let line = line.trim();
        let line_start = line.split_once('-').map(|(start, _)| start).unwrap_or(line);
        if let Ok(line) = line_start.parse::<u32>() {
            if !file.is_empty() {
                return (Some(file.to_owned()), Some(line));
            }
        }
        if !file.is_empty() {
            return (Some(file.to_owned()), None);
        }
    }
    (Some(location.to_owned()), None)
}

fn normalize_delegation_result_list_item(line: &str) -> &str {
    let trimmed = line.trim();
    let text = trimmed
        .strip_prefix('-')
        .or_else(|| trimmed.strip_prefix('*'))
        .or_else(|| trimmed.strip_prefix('+'))
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .unwrap_or(trimmed)
        .trim();
    let digits_len = text.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len > 0
        && let Some(item) = text[digits_len..]
            .strip_prefix(". ")
            .or_else(|| text[digits_len..].strip_prefix(") "))
    {
        return item.trim();
    }
    text
}

fn is_delegation_no_findings_marker(text: &str) -> bool {
    matches!(
        text.trim().to_ascii_lowercase().as_str(),
        "none" | "none." | "no findings" | "no findings." | "no issues found" | "no issues found."
    )
}

fn delegation_result_marker_start(text: &str) -> Option<usize> {
    let mut offset = 0;
    for segment in text.split_inclusive('\n') {
        let line = segment.trim_end_matches('\n').trim_end_matches('\r');
        if line.trim().eq_ignore_ascii_case("## Result") {
            return Some(offset);
        }
        offset += segment.len();
    }
    if offset < text.len() && text[offset..].trim().eq_ignore_ascii_case("## Result") {
        return Some(offset);
    }
    None
}

fn delegation_result_search_window(text: &str) -> &str {
    if text.len() <= DELEGATION_RESULT_PACKET_SEARCH_BYTES {
        return text;
    }
    let mut start = text.len() - DELEGATION_RESULT_PACKET_SEARCH_BYTES;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}
