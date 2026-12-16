// Bounded native catalog pages with an incrementally maintained child index.
// Cursors describe iteration, never principal or execution authority.
// Lock order is StateInner, then delegation_catalog_children; never reverse.
// The bounded in-memory index/page work holds no lock across I/O or await.

use crate::federation::mailbox::participation::{
    FederationParticipationCatalog, FederationParticipationRoot,
};
use crate::federation::mailbox::protocol::federation_mailbox_display_name;
use crate::federation::registry::FederationHostIdentity;
use crate::state::{SessionRecord, StateInner};
use crate::wire::{ApiError, DelegationRecord};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const FEDERATION_CATALOG_SCAN: usize = 64;
pub(crate) const FEDERATION_CATALOG_PAGE: usize = 32;

#[derive(Default)]
// Production boot publishes a complete index and every relationship mutation
// calls mark_delegation_mutated. Fixtures that edit a row or replace the vector
// must use that same contract, including replacements at unchanged length.
// Cold bulk fixture lookup and test-only vector removal may rebuild O(n) here;
// production lookup is warm and production does not remove delegation rows.
pub(crate) struct FederationCatalogChildren {
    by_delegation: BTreeMap<String, (String, String, usize)>,
    pub(crate) children: BTreeMap<String, usize>,
    child_positions: BTreeMap<String, BTreeSet<usize>>,
    parent_positions: BTreeMap<String, BTreeSet<usize>>,
    pub(crate) scan: Option<usize>,
    pub(crate) progress: usize,
}

impl FederationCatalogChildren {
    // Constructed from owned restored records before StateInner is published.
    pub(crate) fn from_records(rows: &[DelegationRecord]) -> Self {
        let mut index = Self::default();
        for (position, row) in rows.iter().enumerate() {
            index.observe(
                &row.id,
                &row.parent_session_id,
                &row.child_session_id,
                position,
            );
        }
        index
    }

    pub(crate) fn ready(&self, records: usize) -> bool {
        self.scan.is_none() && self.by_delegation.len() == records
    }

    pub(crate) fn removed_at(&mut self, position: usize) {
        if let Some(id) = self
            .by_delegation
            .iter()
            .find_map(|(id, (_, _, at))| (*at == position).then(|| id.clone()))
        {
            self.remove(&id);
        }
        self.child_positions.clear();
        self.parent_positions.clear();
        for (parent, child, at) in self.by_delegation.values_mut() {
            if *at > position {
                *at -= 1;
            }
            self.child_positions
                .entry(child.clone())
                .or_default()
                .insert(*at);
            self.parent_positions
                .entry(parent.clone())
                .or_default()
                .insert(*at);
        }
        if let Some(scan) = self.scan.as_mut() {
            if position < *scan {
                *scan -= 1;
            }
        }
    }

    pub(crate) fn observe(&mut self, id: &str, parent: &str, child: &str, position: usize) {
        if self
            .by_delegation
            .get(id)
            .is_some_and(|(old_parent, old_child, at)| {
                old_parent == parent && old_child == child && *at == position
            })
        {
            return;
        }
        self.remove(id);
        self.by_delegation.insert(
            id.to_owned(),
            (parent.to_owned(), child.to_owned(), position),
        );
        *self.children.entry(child.to_owned()).or_default() += 1;
        self.child_positions
            .entry(child.to_owned())
            .or_default()
            .insert(position);
        self.parent_positions
            .entry(parent.to_owned())
            .or_default()
            .insert(position);
    }

    pub(crate) fn remove(&mut self, id: &str) {
        if let Some((parent, child, position)) = self.by_delegation.remove(id) {
            if let Some(positions) = self.child_positions.get_mut(&child) {
                positions.remove(&position);
                if positions.is_empty() {
                    self.child_positions.remove(&child);
                }
            }
            if let Some(positions) = self.parent_positions.get_mut(&parent) {
                positions.remove(&position);
                if positions.is_empty() {
                    self.parent_positions.remove(&parent);
                }
            }
            if let Some(count) = self.children.get_mut(&child) {
                *count -= 1;
                if *count == 0 {
                    self.children.remove(&child);
                }
            }
        }
    }

    pub(crate) fn delegation_for_child(
        &mut self,
        rows: &[DelegationRecord],
        child: &str,
    ) -> Option<usize> {
        // Boot publishes a complete index; production insertion/removal keeps
        // it current. Direct bulk fixture construction may start cold.
        if !self.ready(rows.len()) {
            *self = Self::from_records(rows);
        }
        let position = *self.child_positions.get(child)?.first()?;
        if rows
            .get(position)
            .is_some_and(|row| row.child_session_id == child)
        {
            return Some(position);
        }
        // A direct vector replacement/removal bypassed the mutation helpers.
        // Repair in this existing index owner rather than returning a stale slot.
        *self = Self::from_records(rows);
        self.child_positions.get(child)?.first().copied()
    }

    pub(crate) fn delegation_by_id(
        &mut self,
        rows: &[DelegationRecord],
        id: &str,
    ) -> Option<usize> {
        if !self.ready(rows.len()) {
            *self = Self::from_records(rows);
        }
        let position = self.by_delegation.get(id)?.2;
        if rows.get(position).is_some_and(|row| row.id == id) {
            return Some(position);
        }
        *self = Self::from_records(rows);
        self.by_delegation.get(id).map(|(_, _, position)| *position)
    }

    pub(crate) fn delegation_positions_for_session(
        &mut self,
        rows: &[DelegationRecord],
        session_id: &str,
    ) -> (Vec<usize>, Vec<usize>) {
        if !self.ready(rows.len()) {
            *self = Self::from_records(rows);
        }
        let read_pair = |this: &Self| {
            let as_parent = this
                .parent_positions
                .get(session_id)
                .map(|set| set.iter().copied().collect::<Vec<_>>())
                .unwrap_or_default();
            let as_child = this
                .child_positions
                .get(session_id)
                .map(|set| set.iter().copied().collect::<Vec<_>>())
                .unwrap_or_default();
            (as_parent, as_child)
        };
        let (as_parent, as_child) = read_pair(self);
        #[cfg(test)]
        crate::state::record_persist_delta_plan_stat(|stats| {
            stats.delegation_index_position_visits += as_parent.len() + as_child.len();
        });
        let valid = as_parent.iter().all(|&position| {
            rows.get(position)
                .is_some_and(|row| row.parent_session_id == session_id)
        }) && as_child.iter().all(|&position| {
            rows.get(position)
                .is_some_and(|row| row.child_session_id == session_id)
        });
        if valid {
            return (as_parent, as_child);
        }
        *self = Self::from_records(rows);
        read_pair(self)
    }

    pub(crate) fn child_delegation_positions_for_session(
        &mut self,
        rows: &[DelegationRecord],
        session_id: &str,
    ) -> Vec<usize> {
        if !self.ready(rows.len()) {
            *self = Self::from_records(rows);
        }
        let read_child = |this: &Self| {
            this.child_positions
                .get(session_id)
                .map(|set| set.iter().copied().collect::<Vec<_>>())
                .unwrap_or_default()
        };
        let as_child = read_child(self);
        #[cfg(test)]
        crate::state::record_persist_delta_plan_stat(|stats| {
            stats.delegation_index_position_visits += as_child.len();
        });
        let valid = as_child.iter().all(|&position| {
            rows.get(position)
                .is_some_and(|row| row.child_session_id == session_id)
        });
        if valid {
            return as_child;
        }
        *self = Self::from_records(rows);
        read_child(self)
    }

    // Direct bulk construction can start cold. Production insertions update
    // the index immediately; removals also shift this bounded scan cursor.
    // This bounded catalog scan never clears accumulated maps or restarts on
    // length/status churn; a cold point lookup above can complete it eagerly.
    pub(crate) fn prepare(&mut self, rows: &[DelegationRecord]) -> Option<usize> {
        if self.ready(rows.len()) {
            return None;
        }
        let start = self.scan.unwrap_or(0).min(rows.len());
        let end = start
            .saturating_add(FEDERATION_CATALOG_SCAN)
            .min(rows.len());
        for (offset, row) in rows[start..end].iter().enumerate() {
            self.observe(
                &row.id,
                &row.parent_session_id,
                &row.child_session_id,
                start + offset,
            );
        }
        self.progress = self.progress.saturating_add(end - start);
        if end == rows.len() {
            self.scan = None;
            None
        } else {
            self.scan = Some(end);
            Some(self.progress)
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct FederationCatalogPosition {
    pub(crate) session: usize,
    pub(crate) previous: Option<String>,
    children_progress: usize,
}

pub(crate) fn federation_catalog_root(root: &SessionRecord) -> FederationParticipationRoot {
    FederationParticipationRoot {
        session_id: root.session.id.clone(),
        native_creation_id: root.federation_native_creation_id.clone(),
        binding: root.mailbox_binding().cloned(),
        name: federation_mailbox_display_name(&root.session.name),
        role: root.session.role.clone(),
        automatic: root.federation_mailbox_binding.is_none(),
        catalog_after: None,
    }
}

pub(crate) fn federation_native_catalog_locked(
    inner: &StateInner,
    after: Option<&str>,
    host: FederationHostIdentity,
    central: FederationHostIdentity,
    incarnation: String,
) -> Result<FederationParticipationCatalog, ApiError> {
    inner.require_delegation_inventory()?;
    let mut position: FederationCatalogPosition = after
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| ApiError::bad_request("invalid native catalog cursor"))?
        .unwrap_or_default();
    if position.session > inner.sessions.len()
        || position.session > 0
            && inner
                .sessions
                .get(position.session - 1)
                .is_none_or(|row| Some(&row.session.id) != position.previous.as_ref())
    {
        // A deletion shifts vector positions. Restart the bounded iteration;
        // already-admitted roots are idempotent and routine activity is no error.
        position.session = 0;
        position.previous = None;
    }
    let mut index = inner
        .delegation_catalog_children
        .lock()
        .expect("catalog child index poisoned");
    if let Some(progress) = index.prepare(&inner.delegations) {
        position.children_progress = progress;
        return Ok(FederationParticipationCatalog {
            host,
            central,
            link_incarnation: incarnation,
            roots: Vec::new(),
            next: Some(
                serde_json::to_string(&position)
                    .map_err(|_| ApiError::internal("catalog cursor encoding failed"))?,
            ),
            roles_included: None,
        });
    }
    position.children_progress = 0;
    let mut roots = Vec::with_capacity(FEDERATION_CATALOG_PAGE);
    for _ in 0..FEDERATION_CATALOG_SCAN {
        let Some(root) = inner.sessions.get(position.session) else {
            break;
        };
        position.previous = Some(root.session.id.clone());
        position.session += 1;
        if !root.hidden
            && root.is_local_session()
            && root.session.parent_delegation_id.is_none()
            && !index.children.contains_key(&root.session.id)
        {
            let mut candidate = federation_catalog_root(root);
            candidate.catalog_after = Some(
                serde_json::to_string(&position)
                    .map_err(|_| ApiError::internal("catalog cursor encoding failed"))?,
            );
            roots.push(candidate);
            if roots.len() == FEDERATION_CATALOG_PAGE {
                break;
            }
        }
    }
    let next = if position.session < inner.sessions.len() {
        Some(
            serde_json::to_string(&position)
                .map_err(|_| ApiError::internal("catalog cursor encoding failed"))?,
        )
    } else {
        None
    };
    Ok(FederationParticipationCatalog {
        host,
        central,
        link_incarnation: incarnation,
        roots,
        next,
        roles_included: None,
    })
}
