// Naming-time warning when another named source root in the same Engram store
// already points at the same worktree.
//
// Owns: formatting a bounded warning for `EngramSourceRootResponse.notice`
// whose remedy matches what the caller can actually do, using the shared
// held-claim root classification (`classify_named_root_for_held` in
// `test_run/named_root.rs`).
// Does not own: refusing or resolving test-run registrations
// (`test_run/named_root.rs`), naming persistence or authority transitions
// (`engram/source/roots.rs`), or exact-recovery verification
// (`engram/source/roots/exact_recovery.rs`).
// Split out of `engram/source/roots.rs` to keep it from growing.

use super::EngramWorkSourceRoot;
use crate::engram::check::engram_exact_path_key;
use crate::engram::host_adapter::{EngramAuthorityStoreKey, EngramHeldClaims};
use crate::state::StateInner;
use crate::test_run::{NamedRootHeldClass, classify_named_root_for_held};
use std::path::Path as FsPath;

const SHARED_WORKTREE_WARNING_LIST_LIMIT: usize = 4;

fn format_sibling_list(entries: &[String]) -> String {
    let shown = entries
        .iter()
        .take(SHARED_WORKTREE_WARNING_LIST_LIMIT)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if entries.len() > SHARED_WORKTREE_WARNING_LIST_LIMIT {
        format!(
            "{shown}, and {} more",
            entries.len() - SHARED_WORKTREE_WARNING_LIST_LIMIT
        )
    } else {
        shown
    }
}

fn entry_label(entry: &EngramWorkSourceRoot) -> &str {
    if entry.short_ref.is_empty() {
        entry.work_id.as_str()
    } else {
        entry.short_ref.as_str()
    }
}

fn describe_entry(entry: &EngramWorkSourceRoot, detail: Option<&str>) -> String {
    let label = entry_label(entry);
    match detail {
        Some(detail) => format!(
            "{label} (claim {}, generation {}, {detail})",
            entry.claim_id, entry.generation
        ),
        None => format!(
            "{label} (claim {}, generation {})",
            entry.claim_id, entry.generation
        ),
    }
}

/// Warns when `work_id` is named onto a worktree already named by another work
/// in the same store that affects this session's committed-input test
/// registrations. Naming warns rather than refuses because two works may share
/// a worktree (for example the main checkout or a retained earlier name) and
/// claim handoff can also bring two claims under one holder; test registration
/// still refuses any ambiguous match and never guesses.
pub(super) fn engram_shared_worktree_warning_locked(
    inner: &StateInner,
    session_id: &str,
    store: &EngramAuthorityStoreKey,
    work_id: &str,
    short_ref: &str,
    root: &str,
    common_dir_key: &str,
    held: &EngramHeldClaims,
) -> Option<String> {
    let root_key = engram_exact_path_key(FsPath::new(root));
    let mut held_descriptions = Vec::new();
    let mut has_clearable_held = false;
    let mut has_unclearable_held = false;
    let mut uncertain_omitted = Vec::new();
    let mut unheld_own = Vec::new();

    for other in &inner.engram_work_source_roots {
        if &other.store != store
            || other.work_id == work_id
            || other.common_dir_key != common_dir_key
            || engram_exact_path_key(FsPath::new(&other.root)) != root_key
        {
            continue;
        }
        match classify_named_root_for_held(other, session_id, held, true) {
            NamedRootHeldClass::Held { clearable: true } => {
                has_clearable_held = true;
                held_descriptions.push(describe_entry(other, None));
            }
            NamedRootHeldClass::Held { clearable: false } => {
                has_unclearable_held = true;
                held_descriptions.push(describe_entry(other, Some("no active control binding")));
            }
            NamedRootHeldClass::UncertainOmitted => {
                uncertain_omitted.push(describe_entry(other, None));
            }
            NamedRootHeldClass::ProvenUnheldOwn => {
                unheld_own.push(describe_entry(other, None));
            }
            NamedRootHeldClass::UnverifiedOwnRace | NamedRootHeldClass::UnheldForeign => {}
        }
    }

    let mut parts = Vec::new();
    if !held_descriptions.is_empty() {
        let remedy = match (has_clearable_held, has_unclearable_held) {
            (true, false) => {
                "Use separate worktrees, or clear the other name with termal_name_source_root \
                 (omit path) if it no longer needs this worktree."
            }
            (false, true) => {
                "Use separate worktrees; clearing a held claim requires an active control binding \
                 (for example, it is unavailable while a handoff offer is pending or the run is \
                 no longer active)."
            }
            (true, true) => {
                "Use separate worktrees, or clear a held claim that has an active control binding \
                 with termal_name_source_root (omit path); clearing a claim without an active \
                 control binding is unavailable (for example, while a handoff offer is pending or \
                 the run is no longer active)."
            }
            (false, false) => unreachable!(),
        };
        parts.push(format!(
            "Warning: this worktree is also named by another held claim in this store ({}). \
             Committed-input test runs in this worktree will be refused as ambiguous while more \
             than one held claim names it; no run credits an ambiguous claim. {remedy}",
            format_sibling_list(&held_descriptions),
        ));
    }
    if !uncertain_omitted.is_empty() {
        parts.push(format!(
            "Warning: this worktree also has another named root in this store ({}) whose current \
             hold could not be ruled out because Engram omitted other held claims. Committed-input \
             test runs in this worktree will be refused while ownership is uncertain; use separate \
             worktrees.",
            format_sibling_list(&uncertain_omitted),
        ));
    }
    if !unheld_own.is_empty() {
        let current = if short_ref.is_empty() {
            work_id
        } else {
            short_ref
        };
        parts.push(format!(
            "Note: this worktree still has an earlier retained name you created ({}) for a claim \
             you no longer hold. Launcher committed-input test runs can still bind to `{current}` \
             while it is your sole held claim on this worktree (with a complete held-claims list), \
             but declared-command openings still treat both names as ambiguous until the earlier \
             name is gone. Use separate worktrees, or if that earlier claim has ended (not handed \
             off to another live holder), clear it with termal_name_source_root (omit path) or \
             release it with termal_release_named_root.",
            format_sibling_list(&unheld_own),
        ));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}
