// Shared ownership and capacity for read-only source capture workers.
// Source identity itself is supplied by the configured Engram owner.

use crate::engram::host_adapter::receive_engram_call;
#[cfg(test)]
use crate::engram::source::SourceTestClock;
use crate::host_reads::capture_lifetime::CaptureLifetime;
use std::sync::Arc;
use std::time::Duration;

/// A definitive refusal retained by historical capture paths and Git reads.
#[derive(Clone, Copy, Debug)]
pub(crate) enum SourceBasisRefusal {
    ConfiguredGitFilters,
    #[cfg(test)]
    UnsupportedGitlinks,
}

impl std::fmt::Display for SourceBasisRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::ConfiguredGitFilters => "review verification does not run configured Git filters",
            #[cfg(test)]
            Self::UnsupportedGitlinks => {
                "a content revision does not cover submodules (Git gitlinks are unsupported)"
            }
        })
    }
}

impl std::error::Error for SourceBasisRefusal {}

/// Runs `capture` on its own thread and waits at most `budget` for it. A file
/// read cannot be interrupted, so a capture that overruns stays owned by the
/// host lifetime until shutdown joins it (or retains pending cleanup). `live`
/// counts healthy and abandoned workers; no thread starts while at `limit`.
/// Failure, timeout, panic and capacity exhaustion all leave no capture.
pub(crate) fn bounded_source_capture<T: Send + 'static>(
    live: &Arc<std::sync::atomic::AtomicUsize>,
    lifetime: &Arc<CaptureLifetime>,
    limit: usize,
    budget: Duration,
    capture: impl FnOnce() -> Option<T> + Send + 'static,
) -> Option<T> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Release(Arc<AtomicUsize>);
    impl Drop for Release {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    if live
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
            (count < limit).then_some(count + 1)
        })
        .is_err()
    {
        eprintln!("engram> source not taken: {limit} captures still reading");
        return None;
    }
    let release = Release(live.clone());
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    #[cfg(test)]
    let worker_clock = SourceTestClock::for_worker();
    #[cfg(test)]
    let wait_for_scripted_result = worker_clock.is_some();
    let started = std::time::Instant::now();
    // The caller's wait can expire while the worker remains owned. Nested
    // operations keep their own deadlines; shutdown still cancels and joins.
    let spawned = lifetime.spawn_observer("termal-source-capture", move || {
        #[cfg(test)]
        let _clock = worker_clock.map(|install| install());
        let _release = release;
        let _ = sender.send(capture());
    });
    if let Err(error) = spawned {
        eprintln!("engram> no thread for a source capture: {error}");
        return None;
    }
    #[cfg(test)]
    if wait_for_scripted_result {
        // The fixture drives completion or expiry. A failed worker drops its sender.
        return receiver.recv().ok().flatten();
    }
    receive_engram_call(&receiver, started, budget, "source capture")
        .ok()
        .flatten()
}
