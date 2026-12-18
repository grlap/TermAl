// The ordered delivery projection and its retention boundary, split from
// prompt_delivery.rs. The session row owns the receipts and all authority.
// Keep the wire array in sequence order without shifting unrelated history
// when an older receipt leaves the bounded settled set.
use super::prompt_delivery::{
    PROMPT_DELIVERY_SETTLED_LIMIT, PromptDelivery, PromptDeliveryDisposition, PromptDeliveryView,
};
use rpds::{RedBlackTreeMapSync as OrderedMap, RedBlackTreeSetSync as OrderedSet};
use serde::{Deserialize, Serialize, Serializer};

type Order = (u64, String);

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(from = "Vec<PromptDeliveryView>")]
pub(crate) struct PromptDeliveryViews {
    // Keep the old ambiguous turn alongside its view so replacement and
    // eviction can remove the exact entry, even after a generation is reused.
    tracked: OrderedMap<Order, (PromptDeliveryView, Option<u64>)>,
    ambiguous_turns: OrderedSet<(u64, String)>,
    settled: OrderedSet<Order>,
    // Queue history without receipts follows the tracked entries. A decoded
    // wire array is likewise display-only until rebuilt from local receipts.
    history: OrderedMap<usize, PromptDeliveryView>,
    // A retained queue row can outlive its settled receipt. Preserve its
    // relative position among the other history rows when the receipt ages out.
    covered_history: OrderedMap<String, usize>,
}

impl From<Vec<PromptDeliveryView>> for PromptDeliveryViews {
    fn from(history: Vec<PromptDeliveryView>) -> Self {
        Self {
            history: history.into_iter().enumerate().collect(),
            ..Self::default()
        }
    }
}

impl Serialize for PromptDeliveryViews {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter())
    }
}

impl PromptDeliveryViews {
    pub(crate) fn is_empty(&self) -> bool {
        self.tracked.is_empty() && self.history.is_empty()
    }

    pub(crate) fn iter(&self) -> impl DoubleEndedIterator<Item = &PromptDeliveryView> {
        self.tracked
            .values()
            .map(|(view, _)| view)
            .chain(self.history.values())
    }

    // Generation numbers start over on load. Keep the historical views
    // and their eviction order, but no old attempt owns a new capacity hold.
    pub(crate) fn reset_capacity_holds_after_load(&mut self) {
        self.ambiguous_turns = OrderedSet::default();
    }

    pub(crate) fn has_current_ambiguous_turn(&self, turn: u64) -> bool {
        super::prompt_delivery::count_receipt_work();
        self.ambiguous_turns
            .range((turn, String::new())..)
            .next()
            .is_some_and(|(generation, _)| *generation == turn)
    }

    fn remove_ambiguity(&mut self, key: &Order) {
        if let Some((_, Some(turn))) = self.tracked.get(key) {
            self.ambiguous_turns.remove_mut(&(*turn, key.1.clone()));
        }
    }

    // Both maps use queue positions. A promotion may shift those positions
    // without changing any of the tracked receipts or their eviction order.
    pub(super) fn clear_queue_history(&mut self) {
        self.history = OrderedMap::default();
        self.covered_history = OrderedMap::default();
    }

    pub(super) fn queue_history(&mut self, position: usize, id: &str, covered: bool) {
        if covered {
            self.covered_history.insert_mut(id.to_owned(), position);
        } else {
            self.history.insert_mut(
                position,
                PromptDeliveryView {
                    prompt_id: id.to_owned(),
                    disposition: PromptDeliveryDisposition::Ambiguous,
                    attempt: 0,
                    message_id: None,
                    reason: Some(super::prompt_delivery::UNRECEIPTED_HISTORY_REASON.to_owned()),
                },
            );
        }
    }

    pub(super) fn update(&mut self, id: &str, delivery: &PromptDelivery) {
        let key = (delivery.sequence, id.to_owned());
        if delivery.disposition.is_settled()
            && !delivery.wait_resume.as_ref().is_some_and(|resume| {
                resume.awaiting_row
                    || delivery.entry.is_some()
                    || delivery.disposition == PromptDeliveryDisposition::Ambiguous
            })
            && delivery.remote_prompt.is_none()
            && delivery.federation_operation.is_none()
        {
            self.settled.insert_mut(key.clone());
        } else {
            self.settled.remove_mut(&key);
        }
        let ambiguous = delivery
            .turn_generation
            .filter(|_| delivery.disposition == PromptDeliveryDisposition::Ambiguous);
        // Refreshing an unchanged historical view must not re-arm it.
        if self.tracked.get(&key).and_then(|(_, turn)| *turn) != ambiguous {
            self.remove_ambiguity(&key);
            if let Some(turn) = ambiguous {
                self.ambiguous_turns.insert_mut((turn, id.to_owned()));
            }
        }
        self.tracked.insert_mut(
            key,
            (
                PromptDeliveryView {
                    prompt_id: id.to_owned(),
                    disposition: delivery.disposition,
                    attempt: delivery.attempt,
                    message_id: delivery.message_id.clone(),
                    reason: delivery.reason.clone(),
                },
                ambiguous,
            ),
        );
    }

    // The caller rebuilds position-dependent history once per batch.
    pub(super) fn remove_receipt(&mut self, id: &str, sequence: u64) {
        let key = (sequence, id.to_owned());
        self.remove_ambiguity(&key);
        self.settled.remove_mut(&key);
        self.tracked.remove_mut(&key);
    }

    pub(super) fn pop_excess(&mut self) -> Option<String> {
        if self.settled.size() <= PROMPT_DELIVERY_SETTLED_LIMIT {
            return None;
        }
        let oldest = self.settled.first()?.clone();
        self.settled.remove_mut(&oldest);
        self.remove_ambiguity(&oldest);
        self.tracked.remove_mut(&oldest);
        if let Some(position) = self.covered_history.get(&oldest.1).copied() {
            self.covered_history.remove_mut(&oldest.1);
            self.queue_history(position, &oldest.1, false);
        }
        Some(oldest.1)
    }
}
