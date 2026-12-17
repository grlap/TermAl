// Detached plain worker interference, extracted from lifecycle.rs.
// Mark open launches, turn checks and carried checks in the writer's checkout.
// The test-run registry owns admission, worker lifetime and cleanup evidence.
use super::carried::engram_fence_carried_checks;
use super::lifecycle::engram_mark_open_turn_checks_in_worktrees;
use crate::state::StateInner;
use crate::test_run::plain_writer_root;

pub(super) fn detached_plain_writer_cause(
    inner: &StateInner,
    index: usize,
    root: &str,
) -> Option<String> {
    let writer = inner.other_plain_writer(&inner.sessions[index].session.id, root)?;
    Some(format!(
        "session {} has a detached plain worker ({}) in this worktree",
        writer.initiating_session_id, writer.run_id
    ))
}

/// Registration can arrive between another launcher's start and its POST.
/// Record the write while the worker is still known, including for launch-only
/// observations that have no measured turn check.
pub(crate) fn engram_note_plain_worker(
    inner: &mut StateInner,
    writer: usize,
    root: &str,
    run: &str,
) {
    let sessions = inner.engram_hazard_index.refresh_sessions(&inner.sessions);
    let checks: Vec<_> = sessions
        .active_turn_check_sessions
        .iter()
        .copied()
        .collect();
    let carried: Vec<_> = sessions
        .carried_check_sessions
        .iter()
        .copied()
        .filter(|&other| other != writer)
        .collect();
    let pending: Vec<_> = sessions
        .pending_launcher_sessions
        .iter()
        .copied()
        .filter(|&other| {
            other != writer
                && inner.sessions[other]
                    .pending_launcher_outputs
                    .values()
                    .any(|output| output.plain_overlap(root) == Some(false))
        })
        .collect();
    for other in pending {
        for output in inner.sessions[other].pending_launcher_outputs.values_mut() {
            output.note_plain_worker(root);
        }
    }
    let worktrees = [Some(root.to_owned())];
    let cause =
        format!("another session registered a detached plain worker ({run}) in this worktree");
    engram_mark_open_turn_checks_in_worktrees(
        inner,
        &checks,
        &worktrees,
        plain_writer_root,
        Some(writer),
        &|_| cause.clone(),
    );
    for other in carried {
        engram_fence_carried_checks(
            &mut inner.sessions[other],
            &worktrees,
            plain_writer_root,
            &cause,
        );
    }
}
