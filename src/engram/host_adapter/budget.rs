// Monotonic time for Engram authority/admission operations. Production uses
// real time; positive fixtures explicitly install one shared scripted clock.
// SQLite, transport results and ownership checks remain independent of time.

use crate::state::{AppState, StateInner};
#[cfg(test)]
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;
#[derive(Clone, Default)]
pub(crate) enum EngramBudgetClock {
    #[default]
    Real,
    #[cfg(test)]
    Scripted(Arc<ScriptedEngramBudgetClock>),
}

#[cfg(test)]
pub(crate) struct ScriptedEngramBudgetClock {
    pub(crate) now: Mutex<std::time::Instant>,
    pub(crate) event: Mutex<u64>,
    pub(crate) changed: Condvar,
    pub(crate) waiters: std::sync::atomic::AtomicUsize,
    /// A pinned wall reading and the scripted instant it was pinned at: from
    /// then on the wall time this clock reads moves only with the scripted
    /// clock (`EngramBudgetClock::wall_now`).
    pub(crate) wall: Mutex<Option<(chrono::DateTime<chrono::Utc>, std::time::Instant)>>,
    /// How long, in real time, a scripted driver waits before it treats its
    /// fixture as broken and fails the test (`wait_scripted`,
    /// `wait_for_scripted_waiter`).
    pub(crate) watchdog: Duration,
}

/// The real-time bound on a scripted driver whose fixture never advances it.
/// A driver also waits here for real work, such as a SQLite commit on a busy
/// host, so the bound is the shared deadlock guard and nothing shorter.
#[cfg(test)]
const SCRIPTED_ENGRAM_DRIVER_WATCHDOG: Duration = crate::session::TEST_PHASE_DEADLOCK_GUARD;

impl EngramBudgetClock {
    pub(crate) fn now(&self) -> std::time::Instant {
        match self {
            Self::Real => std::time::Instant::now(),
            #[cfg(test)]
            Self::Scripted(clock) => *clock.now.lock().expect("budget clock mutex poisoned"),
        }
    }

    /// The wall time this clock measures a saved wall-clock deadline from:
    /// real wall time, or, on a scripted clock whose wall reading a fixture
    /// pinned, that reading moved on by the scripted time since.
    #[cfg(test)]
    pub(crate) fn wall_now(&self) -> chrono::DateTime<chrono::Utc> {
        match self {
            Self::Real => chrono::Utc::now(),
            #[cfg(test)]
            Self::Scripted(clock) => {
                let pinned = *clock.wall.lock().expect("budget wall mutex poisoned");
                match pinned {
                    Some((wall, at)) => {
                        wall + chrono::Duration::from_std(self.now().saturating_duration_since(at))
                            .expect("scripted wall time in range")
                    }
                    None => chrono::Utc::now(),
                }
            }
        }
    }

    /// Pins this scripted clock's wall reading at the real wall time now, so
    /// a wall-clock deadline is measured on the scripted clock alone.
    #[cfg(test)]
    pub(crate) fn pin_wall(&self) {
        let Self::Scripted(clock) = self else {
            panic!("only a scripted clock can pin its wall reading");
        };
        let at = self.now();
        *clock.wall.lock().expect("budget wall mutex poisoned") = Some((chrono::Utc::now(), at));
    }

    pub(crate) fn elapsed_since(&self, started: std::time::Instant) -> Duration {
        self.now().saturating_duration_since(started)
    }

    pub(crate) fn notify(&self) {
        #[cfg(test)]
        if let Self::Scripted(clock) = self {
            // A driver's watchdog panics while it holds this lock, which
            // poisons it. Unwinding then drops queued fences, and each fence
            // notifies here. Panicking again would abort the test process and
            // hide every later result, so a poisoned lock is still taken: the
            // counter it guards stays valid.
            let mut event = clock
                .event
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *event = event.checked_add(1).expect("budget event exhausted");
            clock.changed.notify_all();
        }
    }

    #[cfg(test)]
    pub(crate) fn scripted() -> Self {
        Self::scripted_with_watchdog(SCRIPTED_ENGRAM_DRIVER_WATCHDOG)
    }

    /// A scripted clock whose drivers give up after `watchdog` of real time,
    /// for a test of the watchdog itself.
    #[cfg(test)]
    pub(crate) fn scripted_with_watchdog(watchdog: Duration) -> Self {
        Self::Scripted(Arc::new(ScriptedEngramBudgetClock {
            now: Mutex::new(std::time::Instant::now()),
            event: Mutex::new(0),
            changed: Condvar::new(),
            waiters: std::sync::atomic::AtomicUsize::new(0),
            wall: Mutex::new(None),
            watchdog,
        }))
    }

    #[cfg(test)]
    pub(crate) fn advance(&self, duration: Duration) {
        let Self::Scripted(clock) = self else {
            panic!("only a scripted clock can be advanced");
        };
        {
            let mut now = clock.now.lock().expect("budget clock mutex poisoned");
            *now = now
                .checked_add(duration)
                .expect("scripted budget time exhausted");
        }
        self.notify();
    }

    /// Poll while holding only this clock's notification mutex. Polls must
    /// not block or notify the clock. Producers notify AFTER releasing their
    /// result mutex, so completion cannot invert the waiter lock order.
    #[cfg(test)]
    pub(crate) fn wait_scripted<T>(
        &self,
        until: std::time::Instant,
        mut poll: impl FnMut(std::time::Instant) -> Option<T>,
    ) -> Option<T> {
        let Self::Scripted(clock) = self else {
            panic!("scripted driver requires its own clock");
        };
        // This bounds a broken fixture driver, not its logical operation.
        // A watchdog is a test failure and can never acknowledge authority.
        let watchdog = std::time::Instant::now() + clock.watchdog;
        let mut event = clock.event.lock().expect("budget event mutex poisoned");
        loop {
            let now = self.now();
            if let Some(result) = poll(now) {
                return Some(result);
            }
            if now >= until {
                return None;
            }
            let remaining = watchdog.saturating_duration_since(std::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "scripted Engram driver watchdog expired"
            );
            clock
                .waiters
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            clock.changed.notify_all();
            (event, _) = clock
                .changed
                .wait_timeout(event, remaining)
                .expect("budget event mutex poisoned");
            clock
                .waiters
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[cfg(test)]
    pub(crate) fn wait_for_scripted_waiter(&self) {
        let Self::Scripted(clock) = self else {
            panic!("scripted clock required")
        };
        let watchdog = std::time::Instant::now() + clock.watchdog;
        let mut event = clock.event.lock().expect("budget event mutex poisoned");
        while clock.waiters.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            let remaining = watchdog.saturating_duration_since(std::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "scripted waiter never entered its driver"
            );
            (event, _) = clock
                .changed
                .wait_timeout(event, remaining)
                .expect("budget event mutex poisoned");
        }
    }

    #[cfg(test)]
    pub(crate) fn recv_until<T>(
        &self,
        receiver: &mpsc::Receiver<T>,
        until: std::time::Instant,
    ) -> std::result::Result<T, mpsc::RecvTimeoutError> {
        match self {
            Self::Real => receiver.recv_timeout(until.saturating_duration_since(self.now())),
            #[cfg(test)]
            Self::Scripted(_) => self
                .wait_scripted(until, |_| match receiver.try_recv() {
                    Ok(value) => Some(Ok(value)),
                    Err(mpsc::TryRecvError::Disconnected) => {
                        Some(Err(mpsc::RecvTimeoutError::Disconnected))
                    }
                    Err(mpsc::TryRecvError::Empty) => None,
                })
                .unwrap_or(Err(mpsc::RecvTimeoutError::Timeout)),
        }
    }
}

impl StateInner {
    /// The one reader of the state's budget clock. Every snapshot, the
    /// off-lock accessor's and the target constructors' alike, goes through
    /// here, so one operation never mixes two clocks. A transient read of
    /// `now()` counts too: a fixture must choose its clock before any Engram
    /// path has read one.
    pub(crate) fn engram_budget_clock_snapshot(&self) -> EngramBudgetClock {
        #[cfg(test)]
        self.engram_budget_clock_snapshots
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.engram_budget_clock.clone()
    }

    /// A fixture's choice of clock. The first choice must come before any
    /// snapshot: a target or worker holding the old clock would run one
    /// operation on two clocks. A later choice keeps the first one.
    #[cfg(test)]
    pub(crate) fn select_test_engram_budget_clock(
        &mut self,
        clock: EngramBudgetClock,
    ) -> std::result::Result<EngramBudgetClock, &'static str> {
        if !self.engram_budget_clock_selected {
            if self
                .engram_budget_clock_snapshots
                .load(std::sync::atomic::Ordering::SeqCst)
                != 0
            {
                return Err(
                    "a fixture must choose its Engram budget clock before enabling Engram or \
                     starting any target or worker",
                );
            }
            self.engram_budget_clock = clock;
            self.engram_budget_clock_selected = true;
        }
        Ok(self.engram_budget_clock_snapshot())
    }
}

impl AppState {
    pub(crate) fn engram_budget_clock(&self) -> EngramBudgetClock {
        // Real time is the sole production clock. Acquiring the fixture's
        // dependency must not add a new production lock before budget start.
        #[cfg(not(test))]
        {
            EngramBudgetClock::Real
        }
        #[cfg(test)]
        {
            self.inner
                .lock()
                .expect("state mutex poisoned")
                .engram_budget_clock_snapshot()
        }
    }

    /// Chooses a shared scripted clock for this state's Engram operations,
    /// unless a clock was already chosen, and returns the clock in force: a
    /// fixture that enables Engram again keeps its clock.
    #[cfg(test)]
    pub(crate) fn select_test_scripted_engram_budget_clock(&self) -> EngramBudgetClock {
        self.select_test_engram_budget_clock(EngramBudgetClock::scripted())
    }

    /// The choice is made under the state lock; a refused choice panics only
    /// after the lock is released, so the fixture's failure does not poison it.
    #[cfg(test)]
    pub(crate) fn select_test_engram_budget_clock(
        &self,
        clock: EngramBudgetClock,
    ) -> EngramBudgetClock {
        let chosen = self
            .inner
            .lock()
            .expect("state mutex poisoned")
            .select_test_engram_budget_clock(clock);
        chosen.unwrap_or_else(|refusal| panic!("{refusal}"))
    }

    /// Declares that this state's Engram operations run on real time on
    /// purpose, as a budget-expiry test needs, unless a clock was already
    /// chosen.
    #[cfg(test)]
    pub(crate) fn declare_test_real_engram_budget_clock(&self) -> EngramBudgetClock {
        self.select_test_engram_budget_clock(EngramBudgetClock::Real)
    }

    #[cfg(test)]
    pub(crate) fn test_engram_authority_ack_boundary(&self, boundary: &str) {
        let hook = self
            .inner
            .lock()
            .expect("state mutex poisoned")
            .test_engram_authority_ack_boundary
            .clone();
        if let Some(hook) = hook {
            hook(boundary);
        }
    }
}
