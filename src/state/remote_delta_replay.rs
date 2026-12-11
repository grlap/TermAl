// Suppressing exact redeliveries of a remote's deltas: the replay key
// (remote, authority generation, revision and payload identity), the
// payload identity of each delta variant, and the cache bounded per
// remote. Also the key of a remote session's in-flight hydration
// (remote/routes.rs). New file, split from state.rs.

use std::collections::{HashSet, VecDeque};

pub(crate) const REMOTE_DELTA_REPLAY_CACHE_LIMIT: usize = 2048;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct RemoteDeltaReplayKey {
    pub(crate) remote_id: String,
    /// Identifies the connection/config publication that owned this event.
    /// The same remote id, revision, and payload from a replacement endpoint
    /// must never be suppressed by bookkeeping left by its predecessor.
    pub(crate) authority_generation: u64,
    pub(crate) revision: u64,
    pub(crate) payload: RemoteDeltaReplayPayload,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct RemoteDeltaHydrationKey {
    pub(crate) remote_id: String,
    pub(crate) remote_session_id: String,
    pub(crate) authority_generation: u64,
}

/// Semantic identity for one remote delta replay key.
///
/// Every state-mutating field from the corresponding `DeltaEvent` variant must
/// be represented here directly or through a stable fingerprint. The replay
/// cache uses this value to distinguish exact same-revision redeliveries from
/// valid same-revision sibling deltas. See `wire::DeltaEvent` for the source
/// variants and `AppState::apply_remote_delta_event` for the consumer; new wire
/// fields must be added here and pinned by the `remote_delta_replay_key_*`
/// tests.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) enum RemoteDeltaReplayPayload {
    SessionCreated {
        session_id: String,
        message_count: u32,
        session_projection: (String, bool),
        session_mutation_stamp: Option<u64>,
    },
    MessageCreated {
        session_id: String,
        message_id: String,
        message_index: usize,
        message_count: u32,
        message_fingerprint: String,
        preview_fingerprint: String,
        status: u8,
        session_queue_fingerprint: Option<String>,
        session_mutation_stamp: Option<u64>,
        session_seq: Option<u64>,
        body_seq_epoch: Option<String>,
    },
    MessageUpdated {
        session_id: String,
        message_id: String,
        message_index: usize,
        message_count: u32,
        message_fingerprint: String,
        preview_fingerprint: String,
        status: u8,
        session_mutation_stamp: Option<u64>,
        session_seq: Option<u64>,
        body_seq_epoch: Option<String>,
    },
    TextDelta {
        session_id: String,
        message_id: String,
        message_index: usize,
        message_count: u32,
        text_start_byte: usize,
        delta_fingerprint: String,
        preview_fingerprint: Option<String>,
        session_mutation_stamp: Option<u64>,
        session_seq: Option<u64>,
        body_seq_epoch: Option<String>,
    },
    TextReplace {
        session_id: String,
        message_id: String,
        message_index: usize,
        message_count: u32,
        text_fingerprint: String,
        preview_fingerprint: Option<String>,
        session_mutation_stamp: Option<u64>,
        session_seq: Option<u64>,
        body_seq_epoch: Option<String>,
    },
    CommandUpdate {
        session_id: String,
        message_id: String,
        message_index: usize,
        message_count: u32,
        command_fingerprint: String,
        command_language: Option<String>,
        output_fingerprint: String,
        output_language: Option<String>,
        status: u8,
        preview_fingerprint: String,
        session_mutation_stamp: Option<u64>,
        session_seq: Option<u64>,
        body_seq_epoch: Option<String>,
    },
    ParallelAgentsUpdate {
        session_id: String,
        message_id: String,
        message_index: usize,
        message_count: u32,
        agents_fingerprint: String,
        preview_fingerprint: String,
        session_mutation_stamp: Option<u64>,
        session_seq: Option<u64>,
        body_seq_epoch: Option<String>,
    },
    TestRunCardUpdated {
        session_id: String,
        message_id: String,
        message_index: usize,
        message_count: u32,
        run_fingerprint: String,
        preview_fingerprint: String,
        session_mutation_stamp: Option<u64>,
        session_seq: Option<u64>,
        body_seq_epoch: Option<String>,
    },
    ConversationMarkerCreated {
        session_id: String,
        marker_id: String,
        marker_fingerprint: String,
        session_mutation_stamp: Option<u64>,
    },
    ConversationMarkerUpdated {
        session_id: String,
        marker_id: String,
        marker_fingerprint: String,
        session_mutation_stamp: Option<u64>,
    },
    ConversationMarkerDeleted {
        session_id: String,
        marker_id: String,
        session_mutation_stamp: Option<u64>,
    },
    CodexUpdated {
        codex_fingerprint: String,
    },
    OrchestratorsUpdated {
        orchestrator_fingerprints: Vec<String>,
        session_projections: Vec<(String, bool)>,
    },
}

/// Bounded exact remote-delta replay suppression.
///
/// Entries are keyed by remote id, remote revision, and semantic delta payload
/// identity. The per-remote cap is intentionally small because the cache only
/// covers the short same-revision replay window around remote event delivery;
/// older revisions still fall back to the monotonic remote-applied watermark.
/// Per-remote entries are cleared when event-stream continuity is lost. Memory
/// grows linearly with active remote count (`remotes * limit`), which is the
/// fairness tradeoff versus the previous globally-FIFO cache. Insertion is
/// O(total cache size) once a remote is over cap because we scan the shared
/// order queue to evict that remote's oldest entry; this is acceptable while
/// the cache is bounded and only records successfully applied deltas. If this
/// appears in profiles, split storage into per-remote queues to restore O(1)
/// eviction without losing cross-remote isolation.
#[derive(Default)]
pub(crate) struct RemoteDeltaReplayCache {
    pub(crate) keys: HashSet<RemoteDeltaReplayKey>,
    pub(crate) order: VecDeque<RemoteDeltaReplayKey>,
}

impl RemoteDeltaReplayCache {
    pub(crate) fn contains(&self, key: &RemoteDeltaReplayKey) -> bool {
        self.keys.contains(key)
    }

    pub(crate) fn insert(&mut self, key: RemoteDeltaReplayKey) {
        if self.keys.contains(&key) {
            return;
        }
        let remote_id = key.remote_id.clone();
        self.order.push_back(key.clone());
        self.keys.insert(key);
        let mut remote_entry_count = self
            .order
            .iter()
            .filter(|entry| entry.remote_id == remote_id)
            .count();
        while remote_entry_count > REMOTE_DELTA_REPLAY_CACHE_LIMIT {
            let Some(expired_index) = self
                .order
                .iter()
                .position(|entry| entry.remote_id == remote_id)
            else {
                break;
            };
            if let Some(expired) = self.order.remove(expired_index) {
                self.keys.remove(&expired);
                remote_entry_count -= 1;
            }
        }
    }

    pub(crate) fn remove_remote(&mut self, remote_id: &str) -> bool {
        let previous_len = self.keys.len();
        self.keys.retain(|key| key.remote_id != remote_id);
        self.order.retain(|key| key.remote_id != remote_id);
        self.keys.len() != previous_len
    }
}
