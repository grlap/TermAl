// `EngramProjectResetFences`: the fence a project's Engram connection
// transition claims, which gives it a new generation, and releases by
// that generation (engram/host_adapter/connection_reset.rs).
// New file, split from state.rs.

use crate::engram::host_adapter::EngramBudgetClock;
use crate::engram::host_adapter::EngramProjectResetClaim;
use std::collections::HashMap;

#[derive(Default)]
pub(crate) struct EngramProjectResetFences {
    pub(crate) next_generation: u64,
    pub(crate) owners: HashMap<String, u64>,
    last_generation: HashMap<String, u64>,
    /// Exact live connection-transition claim, never restored from history.
    pub(crate) claimed_at: HashMap<String, EngramProjectResetClaim>,
}

impl EngramProjectResetFences {
    pub(crate) fn contains(&self, project_id: &str) -> bool {
        self.owners.contains_key(project_id)
    }

    pub(crate) fn last_generation(&self, project_id: &str) -> u64 {
        self.last_generation.get(project_id).copied().unwrap_or(0)
    }

    #[cfg(test)]
    pub(crate) fn claim(&mut self, project_id: &str) -> Option<u64> {
        self.claim_with_clock(project_id, EngramBudgetClock::default())
    }

    pub(crate) fn claim_with_clock(
        &mut self,
        project_id: &str,
        clock: EngramBudgetClock,
    ) -> Option<u64> {
        if self.contains(project_id) {
            return None;
        }
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        let generation = self.next_generation;
        self.owners.insert(project_id.to_owned(), generation);
        self.last_generation
            .insert(project_id.to_owned(), generation);
        self.claimed_at.insert(
            project_id.to_owned(),
            EngramProjectResetClaim::new(generation, clock),
        );
        Some(generation)
    }

    /// When the fence held for `project_id` was claimed, if one is held.
    #[cfg(test)]
    pub(crate) fn claimed_at(&self, project_id: &str) -> Option<chrono::DateTime<chrono::Utc>> {
        self.claimed_at
            .get(project_id)
            .map(|claim| claim.claimed_at)
    }

    pub(crate) fn is_owned_by(&self, project_id: &str, generation: u64) -> bool {
        self.owners.get(project_id).copied() == Some(generation)
    }

    pub(crate) fn release(&mut self, project_id: &str, generation: u64) -> bool {
        if !self.is_owned_by(project_id, generation) {
            return false;
        }
        self.owners.remove(project_id);
        self.claimed_at.remove(project_id);
        true
    }
}
