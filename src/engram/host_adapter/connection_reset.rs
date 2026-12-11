// Exact-generation ownership for an ordinary Engram connection transition.
// This fences connection replacement and child teardown, never turn admission
// on a remote control result. Observation preferences do not acquire it.

use crate::engram::host_adapter::budget::EngramBudgetClock;
use crate::engram::host_adapter::work_session::ENGRAM_MAX_CALL_TIMEOUT_MS;
use crate::state::StateInner;
use std::time::Duration;

#[derive(Clone)]
pub(crate) struct EngramProjectResetClaim {
    pub(crate) generation: u64,
    #[cfg(test)]
    pub(crate) claimed_at: chrono::DateTime<chrono::Utc>,
    pub(crate) clock: EngramBudgetClock,
    pub(crate) deadline: std::time::Instant,
}

impl EngramProjectResetClaim {
    pub(crate) fn new(generation: u64, clock: EngramBudgetClock) -> Self {
        let deadline = clock.now() + Duration::from_millis(ENGRAM_MAX_CALL_TIMEOUT_MS + 1_000);
        Self {
            generation,
            #[cfg(test)]
            claimed_at: clock.wall_now(),
            clock,
            deadline,
        }
    }
}

impl StateInner {
    pub(crate) fn claim_engram_project_reset(&mut self, project_id: &str) -> Option<u64> {
        let clock = self.engram_budget_clock_snapshot();
        self.engram_project_resets
            .claim_with_clock(project_id, clock)
    }

    pub(crate) fn engram_project_reset_claim(
        &self,
        project_id: &str,
        generation: u64,
    ) -> Option<EngramProjectResetClaim> {
        self.engram_project_resets
            .claimed_at
            .get(project_id)
            .filter(|claim| claim.generation == generation)
            .cloned()
    }
}
