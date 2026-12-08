// The agent readiness cache: the probe's snapshot with its five-second
// lifetime and invalidation, and the evaluator usage limits observed at
// runtime. Under test, an API phase observation and the timer that sends
// it. New file, split from state.rs.

use crate::agent_readiness::collect_agent_readiness;
use crate::wire::AgentReadiness;
#[cfg(test)]
use std::sync::mpsc;
use std::time::Duration;

pub(crate) const AGENT_READINESS_CACHE_TTL: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub(crate) struct AgentReadinessCache {
    pub(crate) snapshot: Vec<AgentReadiness>,
    pub(crate) expires_at: std::time::Instant,
    pub(crate) invalidated: bool,
    // Runtime observations, independent of the five-second installation probe.
    // Claude then Codex; never persisted or reconstructed from transcript prose.
    pub(crate) evaluator_usage_limits: [Option<std::time::Instant>; 2],
    #[cfg(test)]
    pub(crate) phase_sink: Option<mpsc::Sender<TestApiPhaseObservation>>,
}

impl AgentReadinessCache {
    pub(crate) fn fresh(snapshot: Vec<AgentReadiness>) -> Self {
        Self {
            snapshot,
            expires_at: std::time::Instant::now() + AGENT_READINESS_CACHE_TTL,
            invalidated: false,
            evaluator_usage_limits: [None; 2],
            #[cfg(test)]
            phase_sink: None,
        }
    }

    pub(crate) fn needs_refresh(&self, now: std::time::Instant) -> bool {
        self.invalidated || now >= self.expires_at
    }

    pub(crate) fn refresh_probe(&mut self, snapshot: Vec<AgentReadiness>) {
        self.snapshot = snapshot;
        self.expires_at = std::time::Instant::now() + AGENT_READINESS_CACHE_TTL;
        self.invalidated = false;
    }
}

/// Disposable attribution extends the readiness cache's existing owner.
#[cfg(test)]
pub(crate) struct TestApiPhaseObservation {
    pub(crate) phase: &'static str,
    pub(crate) session_id: Option<String>,
    pub(crate) thread_id: std::thread::ThreadId,
    pub(crate) started: std::time::Instant,
    pub(crate) elapsed: Duration,
}

#[cfg(test)]
pub(crate) struct TestApiPhaseTimer {
    pub(crate) sink: mpsc::Sender<TestApiPhaseObservation>,
    pub(crate) observation: TestApiPhaseObservation,
}

#[cfg(test)]
impl Drop for TestApiPhaseTimer {
    fn drop(&mut self) {
        self.observation.elapsed = self.observation.started.elapsed();
        let _ = self.sink.send(TestApiPhaseObservation {
            phase: self.observation.phase,
            session_id: self.observation.session_id.take(),
            thread_id: self.observation.thread_id,
            started: self.observation.started,
            elapsed: self.observation.elapsed,
        });
    }
}

pub(crate) fn fresh_agent_readiness_cache(default_workdir: &str) -> AgentReadinessCache {
    AgentReadinessCache::fresh(collect_agent_readiness(default_workdir))
}
