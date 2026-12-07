// Owns bounded diagnostic retention of unresolved finite-read child handles.
// Does not wait, signal, retry, expose an API, or grant command admission.
// Split from the cleanup boundary in bounded_read_cleanup.rs.

#[cfg(not(windows))]
use crate::capture_lifetime::{CaptureCancellation, current_capture_cancellation};
#[cfg(not(windows))]
use shared_child::SharedChild;
#[cfg(any(not(windows), test))]
use std::collections::VecDeque;
#[cfg(any(not(windows), test))]
use std::io;
#[cfg(any(not(windows), test))]
use std::sync::Arc;
#[cfg(not(windows))]
use std::sync::{Mutex, OnceLock};

#[cfg(any(unix, test))]
pub(crate) trait BoundedReadRetainedIdentity {
    fn same_owner(&self, other: &Self) -> bool;
}

// An uncertain wait can have released the PID even when it returned an error.
// Only the sole waiter's pre-attempt phase permits the initial group signal;
// neither an unknown outcome nor diagnostic retention pins a numeric PID.
#[cfg(any(unix, test))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BoundedReadReapState {
    Unreaped,
    Reaped,
    Unknown,
}

#[cfg(any(unix, test))]
impl BoundedReadReapState {
    pub(crate) fn can_signal(self) -> bool {
        self == Self::Unreaped
    }

    pub(crate) fn wait<T>(&mut self, wait: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        // Mark uncertainty before calling wait: ECHILD and every other error
        // must never leave an apparently unreaped, signalable identity.
        *self = Self::Unknown;
        let status = wait()?;
        *self = Self::Reaped;
        Ok(status)
    }
}

#[cfg(test)]
impl<T> BoundedReadRetainedIdentity for Arc<T> {
    fn same_owner(&self, other: &Self) -> bool {
        Arc::ptr_eq(self, other)
    }
}

#[cfg(any(unix, test))]
pub(crate) struct RetainedBoundedRead<T> {
    pub(crate) pid: u32,
    pub(crate) sequence: u64,
    pub(crate) detail: String,
    pub(crate) retained: bool,
    pub(crate) _owner: T,
}

#[cfg(any(unix, test))]
pub(crate) struct BoundedReadRetainedOwners<T> {
    pub(crate) entries: VecDeque<RetainedBoundedRead<T>>,
    pub(crate) sequence: u64,
}

#[cfg(any(unix, test))]
impl<T> BoundedReadRetainedOwners<T> {
    const CAPACITY: usize = 32;

    pub(crate) fn new() -> Self {
        Self {
            entries: VecDeque::new(),
            sequence: 0,
        }
    }

    pub(crate) fn insert(
        &mut self,
        pid: u32,
        owner: T,
        detail: String,
    ) -> Option<RetainedBoundedRead<T>>
    where
        T: BoundedReadRetainedIdentity,
    {
        // An unresolved reaped owner can arrive after a newer child reused
        // its PID. Refresh only this exact owner; other incarnations remain
        // retained until exact removal or an explicitly reported eviction.
        self.entries
            .retain(|entry| entry.pid != pid || !entry._owner.same_owner(&owner));
        self.sequence = self.sequence.saturating_add(1);
        let evicted = if self.entries.len() == Self::CAPACITY {
            self.entries.pop_front().map(|mut entry| {
                entry.retained = false;
                entry
            })
        } else {
            None
        };
        self.entries.push_back(RetainedBoundedRead {
            pid,
            sequence: self.sequence,
            detail,
            retained: true,
            _owner: owner,
        });
        evicted
    }

    pub(crate) fn remove_reaped_matching(&mut self, pid: u32, matches: impl Fn(&T) -> bool) {
        self.entries
            .retain(|entry| entry.pid != pid || !matches(&entry._owner));
    }

    #[cfg(test)]
    pub(crate) fn remove_reaped(&mut self, pid: u32) {
        self.remove_reaped_matching(pid, |_| true);
    }
}

#[cfg(unix)]
struct RetainedUnixReadOwner {
    process: Arc<SharedChild>,
    capture: Option<Arc<CaptureCancellation>>,
    // Preserve uncertainty as well as confirmed reaping. A future reconcile
    // must not infer a pinned PID from an unsuccessful wait or from this Arc.
    reap_state: BoundedReadReapState,
}

#[cfg(unix)]
impl BoundedReadRetainedIdentity for RetainedUnixReadOwner {
    fn same_owner(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.process, &other.process)
    }
}

#[cfg(unix)]
fn unresolved_bounded_reads() -> &'static Mutex<BoundedReadRetainedOwners<RetainedUnixReadOwner>> {
    static OWNERS: OnceLock<Mutex<BoundedReadRetainedOwners<RetainedUnixReadOwner>>> =
        OnceLock::new();
    OWNERS.get_or_init(|| Mutex::new(BoundedReadRetainedOwners::new()))
}

#[cfg(unix)]
pub(crate) fn retain_unresolved_bounded_read(
    process: Arc<SharedChild>,
    reap_state: BoundedReadReapState,
    detail: String,
) {
    let pid = process.id();
    let capture = current_capture_cancellation();
    if let Some(capture) = &capture {
        capture.retain_read(process.clone());
    }
    let evicted = unresolved_bounded_reads()
        .lock()
        .expect("read owner mutex poisoned")
        .insert(
            pid,
            RetainedUnixReadOwner {
                process,
                capture,
                reap_state,
            },
            detail,
        );
    if let Some(entry) = evicted {
        // SharedChild/Child Drop does not wait or signal. The unreaped child,
        // not this Arc, pins its PID; eviction never touches the numeric group.
        eprintln!(
            "bounded read> pid={} sequence={} reap_state={:?} retained={}: {}",
            entry.pid, entry.sequence, entry._owner.reap_state, entry.retained, entry.detail
        );
    }
}

#[cfg(unix)]
pub(crate) fn remove_reaped_bounded_read(process: &Arc<SharedChild>) {
    unresolved_bounded_reads()
        .lock()
        .expect("read owner mutex poisoned")
        // PID reuse after wait must not remove a newer retained child's row.
        .remove_reaped_matching(process.id(), |owner| {
            let matches = Arc::ptr_eq(&owner.process, process);
            if matches {
                if let Some(capture) = &owner.capture {
                    capture.complete_read(process);
                }
            }
            matches
        });
}
