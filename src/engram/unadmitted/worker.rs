// Observation delivery runs independently of runtime completion. Integration
// supplies EngramSessionState.unadmitted_reports (persisted) and
// unadmitted_worker_running (runtime-only, defaults false on restore).
// Neither field participates in an admission/recovery predicate.

use crate::acceptance::{
    engram_has_ready_named_root_continuation_for_boot,
    engram_has_settled_named_root_continuation_wait,
};
use crate::engram::host_adapter::{
    EngramControlWorkBinding, EngramSessionState, EngramTransportError, sha256_hex,
};
use crate::engram::source::{
    ENGRAM_ADOPTED_PREDECESSOR_REASON, engram_work_source_root_for_claim,
    settle_engram_named_predecessor_locked,
};
use crate::engram::turn_checks::engram_reconcile_claude_consumer;
use crate::engram::unadmitted::capture::{
    EngramRuntimeClosingJob, EngramRuntimeClosingOutcome, EngramRuntimeClosingScope,
    engram_recorded_closing_baseline, unadmitted_observation_timestamp,
};
use crate::engram::unadmitted::closing::{
    EngramFocusNoticeRemedy, closing_focus_moved, closing_focus_publication_allowed,
    mark_closing_focus_publishing, retire_closing_focus_worker,
    runtime_observation_deferred_focus_notice, runtime_observation_focus_notice,
    runtime_observation_focus_return_step, runtime_observation_scope_changed,
};
use crate::engram::unadmitted::delivery::{
    ENGRAM_IDEMPOTENCY_CONFLICT_CODE, EngramRuntimeObservationDelivery,
    EngramRuntimeObservationReport, deliver_runtime_observation_attempt,
    runtime_observation_report_is_durable, runtime_observation_session_entry_is_durable,
};
use crate::messages::{global_message_index, push_message_on_record, session_message_count};
use crate::state::{AppState, SessionRecord};
use crate::turn::{
    BootDeferredOrdinaryWake, attach_boot_deferred_in_flight_wait_guards,
    boot_deferred_human_send_can_reach_human_head_locked,
    claim_boot_deferred_in_flight_wait_tokens_locked, ordinary_queue_dispatch_is_held,
};
use crate::turns::stamp_now;
use crate::wire::{Author, DeltaEvent, Message};
use anyhow::Result;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

enum EngramRuntimeObservationWork<C = EngramRuntimeClosingJob, D = EngramRuntimeObservationReport> {
    Capture(C),
    Deliver(D),
}

// Preparation and uncertain delivery failures use a bounded retry. A
// prepared report can wait for a typed temporary store refusal to clear.
pub(crate) const ENGRAM_RUNTIME_OBSERVATION_MAX_ATTEMPTS: u32 = 8;

// Bounded observation delivery backoff, independent of any turn or queue.
pub(crate) fn runtime_observation_retry_delay(session_id: &str, attempts: u32) -> chrono::Duration {
    const DELAYS_SECONDS: [u64; 6] = [2, 5, 10, 20, 30, 60];
    let index = usize::try_from(attempts.saturating_sub(1))
        .unwrap_or(usize::MAX)
        .min(DELAYS_SECONDS.len() - 1);
    let digest = sha256_hex(format!("{session_id}:{attempts}").as_bytes());
    let spread = u64::from_str_radix(&digest[..8], 16).unwrap_or(0) % 21;
    chrono::Duration::milliseconds((DELAYS_SECONDS[index] * 1000 * (100 + spread) / 100) as i64)
}

fn runtime_observation_retry_wait(
    due: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<Duration> {
    let due = chrono::DateTime::parse_from_rfc3339(due).ok()?;
    due.signed_duration_since(now)
        .to_std()
        .ok()
        .filter(|delay| !delay.is_zero())
}

#[cfg(test)]
pub(crate) fn runtime_observation_retry_due(due: &str, now: chrono::DateTime<chrono::Utc>) -> bool {
    runtime_observation_retry_wait(due, now).is_none()
}

// Retain transport details in the outbox, independently of the fixed notices
// published at installation. This transition also handles restored attempts.
#[cfg(test)]
pub(crate) fn finish_runtime_observation_delivery_attempt(
    report: &mut EngramRuntimeObservationReport,
    session_id: &str,
    envelope_index: usize,
    store_unavailable: bool,
) {
    finish_runtime_observation_delivery_attempt_at(
        report,
        session_id,
        envelope_index,
        store_unavailable,
        chrono::Utc::now(),
    );
}

pub(crate) fn finish_runtime_observation_delivery_attempt_at(
    report: &mut EngramRuntimeObservationReport,
    session_id: &str,
    envelope_index: usize,
    store_unavailable: bool,
    now: chrono::DateTime<chrono::Utc>,
) {
    if let EngramRuntimeObservationDelivery::Pending { last_error } =
        &report.envelopes[envelope_index].delivery
    {
        if store_unavailable {
            report.store_wait_notice_posted = true;
        } else {
            report.attempts = report.attempts.saturating_add(1);
        }
        if !store_unavailable && report.attempts >= ENGRAM_RUNTIME_OBSERVATION_MAX_ATTEMPTS {
            let message = last_error
                .clone()
                .unwrap_or_else(|| "delivery remained uncertain".to_owned());
            report.envelopes[envelope_index].delivery =
                EngramRuntimeObservationDelivery::LocalFailure {
                    code: "runtime_observation_retry_exhausted".to_owned(),
                    message,
                };
            report.attempts = 0;
        }
        report.retry_at = (now
            + runtime_observation_retry_delay(
                session_id,
                if store_unavailable {
                    ENGRAM_RUNTIME_OBSERVATION_MAX_ATTEMPTS
                } else {
                    report.attempts
                },
            ))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    } else {
        report.attempts = 0;
        report.retry_at = unadmitted_observation_timestamp();
    }
}

// Even a retained code may originate in a remote response. Select the public
// vocabulary locally; neither remote messages nor unknown codes are notices.
fn runtime_observation_notice_code(code: &str) -> &'static str {
    match code {
        "invalid_request" => "invalid_request",
        "execution_observation_invalid" => "execution_observation_invalid",
        "execution_observation_basis_mismatch" => "execution_observation_basis_mismatch",
        "execution_observation_policy_basis_mismatch" => {
            "execution_observation_policy_basis_mismatch"
        }
        ENGRAM_IDEMPOTENCY_CONFLICT_CODE => ENGRAM_IDEMPOTENCY_CONFLICT_CODE,
        "runtime_observation_retry_exhausted" => "runtime_observation_retry_exhausted",
        "runtime_observation_invalid_retained_image" => {
            "runtime_observation_invalid_retained_image"
        }
        "runtime_observation_policy_unavailable" => "runtime_observation_policy_unavailable",
        "runtime_observation_scope_changed" => "runtime_observation_scope_changed",
        "runtime_observation_source_refused" => "runtime_observation_source_refused",
        "store_open_refused" => "store_open_refused",
        "legacy_source_input_retired" => "legacy_source_input_retired",
        _ => "runtime_observation_failed",
    }
}

// Process-local retirement barrier. A worker registers before checking the
// stop flag and holds its guard through CAS and persistence, including the
// synchronous fallback. Restore may start only after this registry and the
// persistence thread have both drained.
#[derive(Default)]
pub(crate) struct EngramRuntimeObservationLifetime {
    pub(crate) stopping: std::sync::atomic::AtomicBool,
    pub(crate) installs: Mutex<usize>,
    pub(crate) drained: std::sync::Condvar,
    worker_wakes: Mutex<HashMap<String, (std::thread::ThreadId, mpsc::SyncSender<()>)>>,
    #[cfg(test)]
    pub(crate) install_hook: Mutex<Option<Arc<dyn Fn(&'static str) + Send + Sync>>>,
}

pub(crate) struct EngramRuntimeObservationInstall {
    pub(crate) lifetime: Arc<EngramRuntimeObservationLifetime>,
}

// A single buffered wake covers new work arriving both during the queue
// inspection and after the worker starts waiting. There is one per session.
struct EngramRuntimeObservationWake<'a> {
    lifetime: &'a EngramRuntimeObservationLifetime,
    session_id: &'a str,
    receiver: mpsc::Receiver<()>,
}

impl EngramRuntimeObservationWake<'_> {
    fn wait(&self, delay: Duration) {
        let _ = self.receiver.recv_timeout(delay);
    }
}

impl Drop for EngramRuntimeObservationWake<'_> {
    fn drop(&mut self) {
        let mut wakes = self
            .lifetime
            .worker_wakes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A replacement can register after this worker clears the running flag.
        if wakes
            .get(self.session_id)
            .is_some_and(|(id, _)| *id == std::thread::current().id())
        {
            wakes.remove(self.session_id);
        }
    }
}

impl Drop for EngramRuntimeObservationInstall {
    fn drop(&mut self) {
        let mut count = self
            .lifetime
            .installs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.lifetime.drained.notify_all();
        }
    }
}

impl EngramRuntimeObservationLifetime {
    fn register_worker<'a>(&'a self, session_id: &'a str) -> EngramRuntimeObservationWake<'a> {
        let (sender, receiver) = mpsc::sync_channel(1);
        self.worker_wakes
            .lock()
            .expect("observation wakes poisoned")
            .insert(session_id.to_owned(), (std::thread::current().id(), sender));
        EngramRuntimeObservationWake {
            lifetime: self,
            session_id,
            receiver,
        }
    }

    fn wake_worker(&self, session_id: &str) {
        if let Some((_, wake)) = self
            .worker_wakes
            .lock()
            .expect("observation wakes poisoned")
            .get(session_id)
        {
            let _ = wake.try_send(());
        }
    }

    pub(crate) fn enter(
        self: &Arc<Self>,
        phase: &'static str,
    ) -> Option<EngramRuntimeObservationInstall> {
        let mut count = self
            .installs
            .lock()
            .expect("observation install counter poisoned");
        *count += 1;
        let guard = EngramRuntimeObservationInstall {
            lifetime: self.clone(),
        };
        drop(count);
        if self.stopping.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        #[cfg(test)]
        self.observe(phase);
        #[cfg(not(test))]
        let _ = phase;
        Some(guard)
    }

    pub(crate) fn request_stop(&self) {
        self.stopping
            .store(true, std::sync::atomic::Ordering::Release);
        for (_, wake) in self
            .worker_wakes
            .lock()
            .expect("observation wakes poisoned")
            .values()
        {
            let _ = wake.try_send(());
        }
    }

    pub(crate) fn stop_and_join(&self) {
        self.request_stop();
        #[cfg(test)]
        self.observe("stopping");
        let mut count = self
            .installs
            .lock()
            .expect("observation install counter poisoned");
        while *count != 0 {
            count = self
                .drained
                .wait(count)
                .expect("observation install counter poisoned");
        }
    }

    #[cfg(test)]
    pub(crate) fn observe(&self, phase: &'static str) {
        let hook = self.install_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(phase);
        }
    }
}

impl EngramRuntimeObservationWork<&EngramRuntimeClosingJob, &EngramRuntimeObservationReport> {
    fn due(&self) -> &str {
        match self {
            Self::Capture(job) => &job.retry_at,
            Self::Deliver(report) => &report.retry_at,
        }
    }

    fn claim(self) -> EngramRuntimeObservationWork {
        match self {
            Self::Capture(job) => EngramRuntimeObservationWork::Capture(job.clone()),
            Self::Deliver(report) => EngramRuntimeObservationWork::Deliver(report.clone()),
        }
    }
}

/// How many discharged reports a session keeps in its row. They serve only as
/// a recent local record and a guard against reporting a turn twice, while the
/// row is rewritten on every session commit.
pub(crate) const ENGRAM_DISCHARGED_REPORT_RETENTION: usize = 8;

/// How many eligible terminal closing jobs a session keeps in its row.
/// Mirrors [`ENGRAM_DISCHARGED_REPORT_RETENTION`]: keeps the newest eight
/// unreferenced terminal closing failures as recent local diagnostics while
/// protecting every non-terminal or still-referenced closing job.
pub(crate) const ENGRAM_TERMINAL_CLOSING_JOB_RETENTION: usize = 8;

/// Removes the oldest discharged reports past the retention. Reports that are
/// pending or locally failed still owe something, and never leave here.
fn engram_evict_discharged_reports(reports: &mut Vec<EngramRuntimeObservationReport>) {
    let mut excess = reports
        .iter()
        .filter(|report| report.is_discharged())
        .count()
        .saturating_sub(ENGRAM_DISCHARGED_REPORT_RETENTION);
    reports.retain(|report| {
        let evict = excess > 0 && report.is_discharged();
        excess -= usize::from(evict);
        !evict
    });
}

// Every live reference to `unadmitted_closing_jobs` by `host_turn_ref` must be
// enumerated here so referenced terminal jobs are never evicted; any new
// consumer referencing terminal closing jobs must update this set.
// Because eviction removes only unreferenced terminal jobs while stamp-guarded
// off-lock cuts inspect only non-terminal or protected jobs, in-memory delta-
// pass compaction without bumping `mutation_stamp` remains safe.
#[cfg(test)]
std::thread_local! {
    static RETENTION_REPORT_SCAN_COUNT: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn take_retention_report_scan_count() -> usize {
    RETENTION_REPORT_SCAN_COUNT.with(|count| count.replace(0))
}

fn protected_closing_job_turn_refs(state: &EngramSessionState) -> HashSet<&str> {
    let mut protected = HashSet::new();
    if let Some(trace) = state.unadmitted_active_turn.as_ref() {
        protected.insert(trace.host_turn_ref.as_str());
    }
    if let Some(turn_ref) = state.runtime_closed_turn_ref.as_deref() {
        protected.insert(turn_ref);
    }
    if let Some(hold) = state.closing_focus_hold.as_ref() {
        protected.insert(hold.turn_ref.as_str());
        if let Some(refused) = hold.refused_job.as_ref() {
            protected.insert(refused.trace.host_turn_ref.as_str());
        }
    }
    if let Some(selection) = state.pending_naming_selection.as_ref() {
        if let Some(named_turn_ref) = selection.named_turn_ref.as_deref() {
            protected.insert(named_turn_ref);
        }
        for member in &selection.predecessors {
            protected.insert(member.turn_ref.as_str());
        }
    }
    for continuation in state.named_root_continuations.values() {
        if let Some(wait_for_turn_ref) = continuation.wait_for_turn_ref.as_deref() {
            protected.insert(wait_for_turn_ref);
        }
    }
    for report in &state.unadmitted_reports {
        #[cfg(test)]
        RETENTION_REPORT_SCAN_COUNT.with(|count| count.set(count.get() + 1));
        protected.insert(report.host_turn_ref.as_str());
    }
    protected
}

fn closing_job_is_eligible_for_retention_eviction(
    state: &EngramSessionState,
    protected_refs: &HashSet<&str>,
    job: &EngramRuntimeClosingJob,
) -> bool {
    if job.terminal_failure.is_none() {
        return false;
    }
    if protected_refs.contains(job.trace.host_turn_ref.as_str()) {
        return false;
    }
    !state
        .closing_focus_hold
        .as_ref()
        .and_then(|hold| hold.refused_job.as_ref())
        .is_some_and(|refused| refused == job)
}

fn has_more_terminal_closing_jobs_than_retention(state: &EngramSessionState) -> bool {
    let mut terminal = 0usize;
    for job in &state.unadmitted_closing_jobs {
        if job.terminal_failure.is_some() {
            terminal += 1;
            if terminal > ENGRAM_TERMINAL_CLOSING_JOB_RETENTION {
                return true;
            }
        }
    }
    false
}

fn evictable_terminal_closing_job_flags(state: &EngramSessionState) -> Option<(usize, Vec<bool>)> {
    if !has_more_terminal_closing_jobs_than_retention(state) {
        return None;
    }
    let protected_refs = protected_closing_job_turn_refs(state);
    let mut eligible_count = 0usize;
    let eligible: Vec<bool> = state
        .unadmitted_closing_jobs
        .iter()
        .map(|job| {
            let ok = closing_job_is_eligible_for_retention_eviction(state, &protected_refs, job);
            eligible_count += usize::from(ok);
            ok
        })
        .collect();
    let excess = eligible_count.saturating_sub(ENGRAM_TERMINAL_CLOSING_JOB_RETENTION);
    (excess > 0).then_some((excess, eligible))
}

pub(crate) struct EngramTerminalClosingJobEvictionPlan {
    plan: Option<(usize, Vec<bool>)>,
}

impl EngramTerminalClosingJobEvictionPlan {
    pub(crate) fn has_evictions(&self) -> bool {
        self.plan.is_some()
    }

    pub(crate) fn apply(self, state: &mut EngramSessionState) -> usize {
        let Some((mut excess, eligible)) = self.plan else {
            return 0;
        };
        let evicted = excess;
        let mut flags = eligible.into_iter();
        state.unadmitted_closing_jobs.retain(|_| {
            let is_eligible = flags.next().unwrap_or(false);
            let evict = excess > 0 && is_eligible;
            excess -= usize::from(evict);
            !evict
        });
        evicted
    }
}

/// Computes the bounded terminal closing-job retention plan once without
/// mutating state, so callers can avoid both unnecessary `Arc` clones when no
/// eviction is needed and duplicate scans of retained reports in one snapshot.
pub(crate) fn engram_plan_terminal_closing_job_eviction(
    state: &EngramSessionState,
) -> EngramTerminalClosingJobEvictionPlan {
    EngramTerminalClosingJobEvictionPlan {
        plan: evictable_terminal_closing_job_flags(state),
    }
}

/// Removes the oldest eligible terminal closing jobs past
/// [`ENGRAM_TERMINAL_CLOSING_JOB_RETENTION`]. Non-terminal jobs and any
/// terminal job still referenced by active/closed turn state, opening focus
/// hold, pending naming selection, queued named-root continuations, or
/// retained reports are never evicted.
pub(crate) fn engram_evict_terminal_closing_jobs(state: &mut EngramSessionState) -> usize {
    engram_plan_terminal_closing_job_eviction(state).apply(state)
}

/// Returns the session's closing jobs compacted under
/// [`ENGRAM_TERMINAL_CLOSING_JOB_RETENTION`] without mutating the source
/// record. Used by persistence snapshot paths so even oversized histories loaded
/// from disk shrink on the next ordinary write of the same session.
pub(crate) fn engram_retained_closing_jobs(
    state: &EngramSessionState,
) -> Vec<EngramRuntimeClosingJob> {
    let Some((mut excess, eligible)) = evictable_terminal_closing_job_flags(state) else {
        return state.unadmitted_closing_jobs.clone();
    };
    let mut retained = Vec::with_capacity(state.unadmitted_closing_jobs.len() - excess);
    for (job, is_eligible) in state.unadmitted_closing_jobs.iter().zip(eligible) {
        if excess > 0 && is_eligible {
            excess -= 1;
        } else {
            retained.push(job.clone());
        }
    }
    retained
}

/// Installs a newly settled terminal closing job in settlement order so
/// retention keeps the most recently settled failures ahead of older
/// settlements rather than immediately evicting an older-inserted job whose
/// retries finished after younger siblings. When no later terminal entry
/// exists, the job stays in its slot.
fn install_terminal_closing_job(
    jobs: &mut Vec<EngramRuntimeClosingJob>,
    position: usize,
    failed: EngramRuntimeClosingJob,
) {
    if let Some(last_terminal_after) = jobs[position + 1..]
        .iter()
        .rposition(|job| job.terminal_failure.is_some())
    {
        jobs.remove(position);
        jobs.insert(position + last_terminal_after + 1, failed);
    } else {
        jobs[position] = failed;
    }
}

impl AppState {
    // Reuse the binding/readiness owner's process-local fences. Restore does
    // not persist the work binding, so its absence before rebind is not proof
    // that the immutable closing scope changed. Delivery needs no current bind.
    pub(crate) fn runtime_observation_capture_waits_for_binding(record: &SessionRecord) -> bool {
        record.engram.source_root_bind_owner.is_some()
    }

    // Called after closing capture and by post-listen boot for restored
    // reports. Repeated calls coalesce under the state lock. A turn callback
    // never joins this worker or waits for a producer/persistence reply.
    pub(crate) fn start_runtime_observation_worker(&self, session_id: &str) {
        {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            // Read under the lock that marks a worker running: a kick that
            // takes this lock after the stop was requested marks none. One
            // that read the flag just before the request may still mark
            // one, and the worker it starts retires without a pass.
            if self
                .runtime_observation_lifetime
                .stopping
                .load(std::sync::atomic::Ordering::Acquire)
            {
                drop(inner);
                // A retired lifetime reads no focus, so nothing may wait for
                // it. The hold ends without starting anything: the host is
                // stopping.
                self.release_closing_focus_hold(session_id);
                return;
            }
            let Some(index) = inner.find_session_index(session_id) else {
                return;
            };
            let state = &mut inner.sessions[index].engram;
            if state.unadmitted_worker_running {
                self.runtime_observation_lifetime.wake_worker(session_id);
                return;
            }
            if state
                .unadmitted_reports
                .iter()
                .all(|report| report.is_settled())
                && state
                    .unadmitted_closing_jobs
                    .iter()
                    .all(|job| job.terminal_failure.is_some())
            {
                return;
            }
            state.unadmitted_worker_running = true;
        }
        let state = self.clone();
        let worker_session = session_id.to_owned();
        let spawned = self
            .capture_lifetime
            .spawn_observer("termal-unadmitted-observation", move || {
                state.run_runtime_observation_worker(&worker_session)
            });
        if let Err(error) = spawned {
            let released = {
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                inner.find_session_index(session_id).is_some_and(|index| {
                    retire_closing_focus_worker(&mut inner.sessions[index].engram)
                })
            };
            eprintln!("engram> observation worker for {session_id} did not start: {error}");
            if released {
                self.dispatch_after_closing_focus_hold(session_id);
            }
        }
    }

    pub(crate) fn run_runtime_observation_worker(&self, session_id: &str) {
        self.run_runtime_observation_worker_with_clock(session_id, chrono::Utc::now);
    }

    pub(crate) fn run_runtime_observation_worker_with_clock(
        &self,
        session_id: &str,
        now: impl Fn() -> chrono::DateTime<chrono::Utc>,
    ) {
        let shutdown = self.subscribe_shutdown_signal();
        let wake = self
            .runtime_observation_lifetime
            .register_worker(session_id);
        // Set when the entry just taken had no saved copy in the store.
        let mut held_job_first = false;
        while !*shutdown.borrow()
            && !self
                .runtime_observation_lifetime
                .stopping
                .load(std::sync::atomic::Ordering::Acquire)
        {
            #[cfg(test)]
            self.runtime_observation_lifetime.observe("retry_inspected");
            let candidate = {
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                let Some(index) = inner.find_session_index(session_id) else {
                    return;
                };
                let capture_waits =
                    Self::runtime_observation_capture_waits_for_binding(&inner.sessions[index]);
                let state = &mut inner.sessions[index].engram;
                let now = now();
                let pending = state
                    .unadmitted_reports
                    .iter()
                    .filter(|report| !report.is_settled())
                    .map(EngramRuntimeObservationWork::Deliver);
                let closing = state
                    .unadmitted_closing_jobs
                    .iter()
                    .filter(|job| !capture_waits && job.terminal_failure.is_none())
                    .map(EngramRuntimeObservationWork::Capture);
                // After an entry the store had no saved copy of, the closing
                // job a queued prompt waits for goes first once it is due.
                // An entry that is never saved, for example in a row the
                // store refuses, must not keep the worker from that job.
                let held = std::mem::take(&mut held_job_first)
                    .then_some(state.closing_focus_hold.as_ref())
                    .flatten()
                    .and_then(|hold| {
                        state.unadmitted_closing_jobs.iter().find(|job| {
                            !capture_waits
                                && job.terminal_failure.is_none()
                                && job.trace.host_turn_ref == hold.turn_ref
                                && runtime_observation_retry_wait(&job.retry_at, now).is_none()
                        })
                    });
                let held_first = held.is_some();
                let pending = match held {
                    Some(job) => Some(EngramRuntimeObservationWork::Capture(job)),
                    None => pending
                        .into_iter()
                        .chain(closing)
                        .min_by(|left, right| left.due().cmp(right.due())),
                };
                let Some(work) = pending else {
                    // Whatever is left cannot decide a focus any more, for
                    // example a capture that waits for a root binding.
                    let released = retire_closing_focus_worker(state);
                    drop(inner);
                    if released {
                        self.dispatch_after_closing_focus_hold(session_id);
                    }
                    #[cfg(test)]
                    self.runtime_observation_lifetime.observe("idle");
                    return;
                };
                if let Some(delay) = runtime_observation_retry_wait(work.due(), now) {
                    drop(inner);
                    #[cfg(test)]
                    self.runtime_observation_lifetime.observe("retry_parked");
                    wake.wait(delay);
                    continue;
                }
                let work = work.claim();
                (inner.engram_host_adapter.clone(), work, held_first)
            };
            let (adapter, work, held_first) = candidate;
            #[cfg(test)]
            self.runtime_observation_lifetime.observe("retry_claimed");
            if let EngramRuntimeObservationWork::Capture(job) = work {
                // In particular the policy-pin phase must reach SQLite before
                // any filesystem measurement uses it, including after restart.
                if !runtime_observation_session_entry_is_durable(
                    &self.persistence_path,
                    session_id,
                    "engramUnadmittedClosingJobs",
                    &serde_json::to_value(&job).expect("closing job serializes"),
                )
                .unwrap_or(false)
                {
                    // A row the store refused never becomes durable here:
                    // the next opening must not wait for this closing read.
                    self.release_closing_focus_hold_refused_by_store(session_id);
                    held_job_first = !held_first;
                    wake.wait(Duration::from_millis(100));
                    continue;
                }
                let Some(_slot) = self.runtime_retry_slots.try_acquire() else {
                    wake.wait(Duration::from_millis(100));
                    continue;
                };
                let result = self.capture_runtime_observation_report(session_id, &job);
                if *shutdown.borrow() {
                    break;
                }
                // What the install left decides the hold, not what the pass
                // returned: a result that was not installed, because the job
                // changed while the pass ran, has published nothing and has
                // charged the job no failure, and the job's next pass reads
                // the focus again. A failure that was installed holds nothing
                // unless a pass of this job has found the focus moved.
                let failed = result.is_err();
                let installed = self
                    .install_runtime_closing_result(session_id, &job, result)
                    .unwrap_or_else(|error| {
                        eprintln!("engram> runtime closing capture was not saved: {error:#}");
                        true
                    });
                self.settle_closing_focus_hold(
                    session_id,
                    &job.trace.host_turn_ref,
                    failed && installed,
                );
                continue;
            }
            let EngramRuntimeObservationWork::Deliver(report) = work else {
                unreachable!();
            };
            // No serialized request can leave before its exact session-row
            // image exists. This wait is private to delivery, not the lane.
            match runtime_observation_report_is_durable(&self.persistence_path, session_id, &report)
            {
                Ok(true) => {
                    self.release_named_selection_after_durable_capture(session_id, &report);
                }
                Ok(false) | Err(_) => {
                    // The same refused row also carries the closing job a
                    // later opening may wait for.
                    self.release_closing_focus_hold_refused_by_store(session_id);
                    held_job_first = !held_first;
                    wake.wait(Duration::from_millis(100));
                    continue;
                }
            }
            let Some(_slot) = self.runtime_retry_slots.try_acquire() else {
                wake.wait(Duration::from_millis(100));
                continue;
            };
            if *shutdown.borrow() {
                break;
            }
            let Some(envelope_index) = report.pending() else {
                continue;
            };
            let timeout = Duration::from_millis(report.call_timeout_ms);
            let next =
                deliver_runtime_observation_attempt(&adapter, &report, envelope_index, timeout);
            // A reply arriving after this process was shut down cannot
            // overwrite a restarted host's pending image. That host replays
            // the retained request and validates its own immutable receipt.
            if *shutdown.borrow() {
                break;
            }
            let (mut next, store_unavailable) = match next {
                Ok(next) => next,
                Err(error) => {
                    let mut failed = report.next_version();
                    failed.envelopes[envelope_index].delivery =
                        EngramRuntimeObservationDelivery::LocalFailure {
                            code: "runtime_observation_invalid_retained_image".to_owned(),
                            message: error.message,
                        };
                    (failed, false)
                }
            };
            finish_runtime_observation_delivery_attempt_at(
                &mut next,
                session_id,
                envelope_index,
                store_unavailable,
                now(),
            );
            if let Err(error) =
                self.install_runtime_observation_result(session_id, &report, next, envelope_index)
            {
                eprintln!(
                    "engram> observation settlement for {} is not saved: {error:#}",
                    report.host_turn_ref
                );
            } else {
                #[cfg(test)]
                self.runtime_observation_lifetime
                    .observe("delivery_installed");
            }
        }
        // The loop ends only when the host retires. A remaining hold ends
        // with this worker and starts nothing: no closing read decided it,
        // and the queued prompt is kept for the next start.
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        if let Some(index) = inner.find_session_index(session_id) {
            retire_closing_focus_worker(&mut inner.sessions[index].engram);
        }
    }

    // Reuse delivery's exact persisted-row readback, before any network send.
    fn release_named_selection_after_durable_capture(
        &self,
        session_id: &str,
        report: &EngramRuntimeObservationReport,
    ) {
        let released = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session_id) else {
                return;
            };
            let record = &mut inner.sessions[index];
            if !record
                .engram
                .unadmitted_reports
                .iter()
                .any(|current| current == report)
            {
                return;
            }
            record
                .engram
                .durable_runtime_captures
                .insert(report.host_turn_ref.clone());
            let retained_reports = &record.engram.unadmitted_reports;
            record.engram.durable_runtime_captures.retain(|turn| {
                retained_reports
                    .iter()
                    .any(|retained| &retained.host_turn_ref == turn)
            });
            let Some(selection) = record.engram.pending_naming_selection.as_mut() else {
                return;
            };
            if selection.applied_in_generation.is_some() {
                return;
            }
            let Some(member) = selection
                .predecessors
                .iter_mut()
                .find(|member| member.turn_ref == report.host_turn_ref)
            else {
                return;
            };
            if member.capture_durable {
                return;
            }
            member.capture_durable = true;
            true
        };
        if released {
            self.dispatch_after_named_predecessor_settlement(session_id);
        }
    }

    pub(crate) fn dispatch_after_named_predecessor_settlement(&self, session_id: &str) {
        match self.dispatch_next_queued_turn_with_prompt(session_id, false) {
            Ok(Some(started)) => {
                self.deliver_queued_turn_dispatch(started);
            }
            Ok(None) => {}
            Err(error) => {
                eprintln!("runtime observation> successor dispatch remains queued: {error:#}")
            }
        }
    }

    /// Installs what one closing pass returned on the job it ran from, and
    /// answers whether it did: `false` when the job changed or left while
    /// the pass ran, or when nothing may be installed now, so that the
    /// result was dropped and the job stands as it was.
    pub(crate) fn install_runtime_closing_result(
        &self,
        session_id: &str,
        expected: &EngramRuntimeClosingJob,
        result: Result<EngramRuntimeClosingOutcome, EngramTransportError>,
    ) -> Result<bool> {
        let Some(_install) = self.runtime_observation_lifetime.enter("capture") else {
            return Ok(false);
        };
        let (result, mut prospective_focus) = match result {
            Ok(EngramRuntimeClosingOutcome::ReportWithFocus {
                report,
                source_refusal,
                target,
                binding,
                deadline,
            }) => (
                Ok(EngramRuntimeClosingOutcome::Report(report, source_refusal)),
                Some((target, binding, deadline)),
            ),
            Ok(EngramRuntimeClosingOutcome::FailedWithFocus {
                error,
                target,
                binding,
                deadline,
            }) => (Err(error), Some((target, binding, deadline))),
            result => (result, None),
        };
        let reported = result.is_ok();
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return Ok(false);
        };
        let original_for_continuation_rollback = (!inner.sessions[index]
            .engram
            .named_root_continuations
            .is_empty())
        .then(|| inner.sessions[index].clone());
        // Recovery may have started while off-lock capture was in flight.
        // Its completion re-kicks this worker; do not spend an attempt or
        // install a stale policy/report/error while that fence is raised.
        if Self::runtime_observation_capture_waits_for_binding(&inner.sessions[index]) {
            return Ok(false);
        }
        // A definitive off-lock refusal belongs to the captured scope only.
        // If that scope moved, retain the existing scope-change diagnosis
        // rather than installing the old workspace's refusal on its successor.
        let result = if result
            .as_ref()
            .is_err_and(|error| error.code.as_deref() == Some("runtime_observation_source_refused"))
        {
            match expected.scope.require_current(&inner, session_id) {
                Ok(()) => result,
                Err(error) => Err(error),
            }
        } else {
            result
        };
        if matches!(&result, Ok(EngramRuntimeClosingOutcome::Unclaimed)) {
            expected
                .scope
                .require_current(&inner, session_id)
                .map_err(|error| anyhow::anyhow!("{}", error.message))?;
        }
        if let Ok(EngramRuntimeClosingOutcome::Binding(scope)) = &result {
            expected
                .scope
                .require_current(&inner, session_id)
                .map_err(|error| anyhow::anyhow!("{}", error.message))?;
            let current = EngramRuntimeClosingScope::capture_with_binding(
                &inner,
                session_id,
                scope.binding.as_ref(),
            )
            .map_err(anyhow::Error::msg)?;
            if scope.mismatch(&current).is_some() {
                return Ok(false);
            }
        }
        if matches!(&result, Ok(EngramRuntimeClosingOutcome::Report(..)))
            && inner.sessions[index]
                .engram
                .unadmitted_closing_jobs
                .iter()
                .any(|job| job == expected)
        {
            // Off-lock measurement produced a candidate, not an immutable
            // report. A newly discovered retained hazard invalidates that
            // candidate before any request can be persisted or sent.
            engram_reconcile_claude_consumer(&mut inner, index);
            if !inner.sessions[index]
                .engram
                .unadmitted_closing_jobs
                .iter()
                .any(|job| job == expected)
            {
                self.persist_session_internal_locked(&inner, session_id)?;
                return Ok(false);
            }
        }
        let local_label = |of: &EngramControlWorkBinding| {
            engram_work_source_root_for_claim(
                &inner.engram_work_source_roots,
                &expected.scope.store,
                &of.work_id,
                &of.claim_id,
            )
            .map(|root| root.short_ref.clone())
        };
        let (focus_label, left_label) = match &result {
            Ok(EngramRuntimeClosingOutcome::FocusChanged { binding, .. }) => (
                local_label(binding),
                expected.scope.binding.as_ref().and_then(local_label),
            ),
            _ => (None, None),
        };
        let state = &mut inner.sessions[index].engram;
        let Some(position) = state
            .unadmitted_closing_jobs
            .iter()
            .position(|job| job == expected)
        else {
            return Ok(false);
        };
        let mut diagnostic = None;
        // Set when the job ends by a failure after a pass of it found the
        // focus on another item: with that pass's target, or without one
        // when the last pass got no further than its own reads.
        let mut terminal_focus = None;
        match result {
            Ok(EngramRuntimeClosingOutcome::BindingRecoveryPending) => return Ok(false),
            Ok(EngramRuntimeClosingOutcome::Unclaimed) => {
                state.unadmitted_closing_jobs.remove(position);
            }
            Ok(EngramRuntimeClosingOutcome::Binding(scope)) => {
                let job = &mut state.unadmitted_closing_jobs[position];
                job.scope = scope;
                job.attempts = 0;
                job.retry_at = unadmitted_observation_timestamp();
                job.last_error = None;
            }
            Ok(EngramRuntimeClosingOutcome::Policy(policy)) => {
                let job = &mut state.unadmitted_closing_jobs[position];
                job.policy = Some(policy);
                job.attempts = 0;
                job.retry_at = unadmitted_observation_timestamp();
                job.last_error = None;
            }
            Ok(EngramRuntimeClosingOutcome::FocusChanged {
                binding,
                mismatch,
                refreshed,
                left_held,
            }) => {
                let error = runtime_observation_scope_changed(
                    &expected.scope,
                    mismatch,
                    &format!("canonical claim {} / {}", binding.work_id, binding.claim_id),
                );
                let mut failed = expected.failed(session_id, &error);
                failed.terminal_failure = Some(error.message);
                install_terminal_closing_job(&mut state.unadmitted_closing_jobs, position, failed);
                // While the next opening waits for another turn's closing
                // job, this one could publish nothing, and that job's read
                // decides the association: the transcript says so, and the
                // next prompt is told by that job alone.
                let notice = if closing_focus_publication_allowed(
                    state,
                    &expected.trace.host_turn_ref,
                    false,
                ) {
                    let mut notice = runtime_observation_focus_notice(
                        &expected.trace.host_turn_ref,
                        focus_label.as_deref(),
                        EngramFocusNoticeRemedy::of(
                            state,
                            &expected.scope.store,
                            &binding,
                            refreshed,
                        ),
                    );
                    if refreshed && left_held {
                        // The session's turns left a claim it still holds:
                        // the same prompt names the write that returns them.
                        notice.push(' ');
                        notice.push_str(&runtime_observation_focus_return_step(
                            left_label.as_deref(),
                        ));
                    }
                    state.set_pending_source_root_line(notice.clone());
                    notice
                } else {
                    runtime_observation_deferred_focus_notice(
                        &expected.trace.host_turn_ref,
                        focus_label.as_deref(),
                    )
                };
                diagnostic = Some(notice);
            }
            Ok(EngramRuntimeClosingOutcome::Report(report, source_refusal)) => {
                if expected
                    .scope
                    .historical_fields
                    .get("adopted_successor_reason")
                    .and_then(Value::as_str)
                    == Some(ENGRAM_ADOPTED_PREDECESSOR_REASON)
                {
                    diagnostic = Some(format!(
                        "Runtime-started turn {} retained as uncertain and unadmitted: {}. Its checks remain uncredited.",
                        expected.trace.host_turn_ref, ENGRAM_ADOPTED_PREDECESSOR_REASON
                    ));
                }
                if !state
                    .unadmitted_reports
                    .iter()
                    .any(|existing| existing.host_turn_ref == report.host_turn_ref)
                {
                    if let Some(refusal) = source_refusal {
                        diagnostic = Some(format!(
                            "Runtime-started turn {} has no measured source: {}. Only its outcome and observed checks are being reported to Engram; its checks remain uncredited.",
                            report.host_turn_ref, refusal
                        ));
                    }
                    state.unadmitted_reports.push(report);
                }
                if prospective_focus.is_some() {
                    // The job leaves with its report; the focus it found is
                    // published below, and the next opening waits for that.
                    mark_closing_focus_publishing(state, &expected.trace.host_turn_ref);
                }
                state.unadmitted_closing_jobs.remove(position);
            }
            Ok(
                EngramRuntimeClosingOutcome::ReportWithFocus { .. }
                | EngramRuntimeClosingOutcome::FailedWithFocus { .. },
            ) => unreachable!(),
            Err(error) => {
                let failed = expected.failed(session_id, &error);
                let definitive = matches!(
                    error.code.as_deref(),
                    Some(
                        "runtime_observation_scope_changed" | "runtime_observation_source_refused"
                    )
                );
                let exhausted =
                    !definitive && failed.attempts >= ENGRAM_RUNTIME_OBSERVATION_MAX_ATTEMPTS;
                if definitive || exhausted {
                    let code = if exhausted {
                        "runtime_observation_retry_exhausted"
                    } else {
                        runtime_observation_notice_code(error.code.as_deref().unwrap_or(""))
                    };
                    let reason = match code {
                        "runtime_observation_scope_changed" => "source scope changed",
                        "runtime_observation_source_refused" => "source capture was refused",
                        _ => "report preparation failed",
                    };
                    let detail = error
                        .observation_scope_mismatch
                        .as_ref()
                        .map_or_else(String::new, |mismatch| format!(" ({mismatch})"));
                    let mut notice = format!(
                        "Runtime-started turn {} not reported to Engram ({code}): {reason}{detail}. Its checks remain uncredited.",
                        expected.trace.host_turn_ref
                    );
                    if exhausted {
                        notice.push_str(" Report preparation reached its retry limit. No observation was sent. The original closing facts and error remain retained locally. Check the Engram producer and store before running later observations.");
                    }
                    diagnostic = Some(notice);
                    let mut failed = failed;
                    failed.terminal_failure = Some(error.message);
                    install_terminal_closing_job(
                        &mut state.unadmitted_closing_jobs,
                        position,
                        failed,
                    );
                    // No further attempt needs the association this turn
                    // opened with. A focus that a pass of this job found on
                    // another item is published below, from a fresh read and
                    // within a budget of its own: the read that found it is
                    // as old as the failed attempts, and this last pass may
                    // have read no focus at all. Only the job a later opening
                    // waits for does so (`closing_focus_publication_allowed`).
                    let found = prospective_focus.take();
                    if closing_focus_moved(state, &expected.trace.host_turn_ref) {
                        terminal_focus = Some(found.map(|(target, _, _)| target));
                        mark_closing_focus_publishing(state, &expected.trace.host_turn_ref);
                    }
                } else {
                    state.unadmitted_closing_jobs[position] = failed;
                    // The retry prepares the report under the association
                    // this turn opened with, and reads the focus again:
                    // nothing is published from this pass.
                    prospective_focus = None;
                }
            }
        }
        if let Some(target @ None) = terminal_focus.as_mut() {
            *target = Self::engram_source_root_target_locked(&inner, session_id)
                .ok()
                .flatten()
                .map(Box::new);
        }
        let predecessor_released = settle_engram_named_predecessor_locked(&mut inner, index, None);
        let continuation_released = engram_has_settled_named_root_continuation_wait(
            &inner.sessions[index],
            &expected.trace.host_turn_ref,
        );
        engram_evict_terminal_closing_jobs(&mut inner.sessions[index].engram);
        let has_diagnostic = diagnostic.is_some() || predecessor_released;
        if let Some(text) = diagnostic {
            let message = Message::Text {
                attachments: Vec::new(),
                id: inner.next_message_id(),
                timestamp: stamp_now(),
                author: Author::System,
                text,
                expanded_text: None,
                source: None,
            };
            push_message_on_record(&mut inner.sessions[index], message);
        }
        inner.stamp_session_at_index(index);
        let persist_result = if has_diagnostic {
            self.commit_session_locked(&mut inner, session_id)
                .map(|_| ())
        } else {
            self.persist_session_internal_locked(&inner, session_id)
        };
        if let Err(error) = persist_result {
            if let Some(original) = original_for_continuation_rollback {
                // Keep the awaited closing job/report unsettled in memory so
                // the worker retries durability instead of stranding waiting
                // continuations on an unsaved in-memory state.
                inner.sessions[index] = original;
                inner.stamp_session_at_index(index);
            }
            return Err(error);
        }
        let focus_generation = inner.sessions[index].active_turn_generation;
        let ready_for_session = inner.boot_queue_predecessors_ready_for_session(session_id);
        if !ready_for_session && (predecessor_released || continuation_released) {
            inner
                .engram_post_naming_boot_wakes
                .insert(session_id.to_owned());
        }
        let wake_continuation = continuation_released && ready_for_session;
        drop(inner);
        drop(_install);
        if (predecessor_released && ready_for_session) || wake_continuation {
            self.dispatch_after_named_predecessor_settlement(session_id);
        }
        // Both fields live in the same session row: a prospective cache
        // publication must retain the old immutable report in that row too.
        // A crash must never leave only a moved cache and an unprepared job.
        let after_failure = terminal_focus.is_some();
        let refused = match (prospective_focus, terminal_focus) {
            (Some((target, binding, deadline)), _) => self
                .refresh_runtime_observation_focus_after_report(
                    session_id, expected, &target, &binding, deadline,
                )
                .err(),
            (None, Some(target)) => self
                .refresh_runtime_observation_focus_after_failure(
                    session_id,
                    expected,
                    target.as_deref(),
                )
                .err(),
            (None, None) => None,
        };
        if let Some(error) = refused {
            eprintln!(
                "engram> prospective observation focus refresh refused: {}",
                error.message
            );
            self.notice_runtime_observation_focus_refusal(
                session_id,
                expected,
                focus_generation,
                reported,
                after_failure,
            )?;
        }
        #[cfg(test)]
        self.runtime_observation_lifetime
            .observe("closing_installed");
        Ok(true)
    }

    // Only this immutable historical entry changes, older discharged reports
    // leave (`engram_evict_discharged_reports`), and one baseline: when
    // Engram records the newest closed turn's source sighting under the
    // session's current binding, that sighting becomes the next turn's
    // baseline (`engram_recorded_closing_baseline`). A successor runtime,
    // current binding, queue and grant are not upgraded by a successful old
    // receipt. Refusal diagnostics are inserted with the settlement under the
    // same lock and leave the current preview.
    pub(crate) fn install_runtime_observation_result(
        &self,
        session_id: &str,
        expected: &EngramRuntimeObservationReport,
        next: EngramRuntimeObservationReport,
        envelope_index: usize,
    ) -> Result<()> {
        let Some(_install) = self.runtime_observation_lifetime.enter("delivery") else {
            return Ok(());
        };
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return Ok(());
        };
        let Some(position) = inner.sessions[index]
            .engram
            .unadmitted_reports
            .iter()
            .position(|report| report == expected)
        else {
            return Ok(());
        };
        let diagnostic = match &next.envelopes[envelope_index].delivery {
            EngramRuntimeObservationDelivery::Pending { .. }
                if next.store_wait_notice_posted && !expected.store_wait_notice_posted =>
            {
                Some(format!(
                    "Reporting runtime-started turn {} to Engram is pending: the store is temporarily unavailable. Check Engram readiness and resolve any reported repair. TermAl will retry the retained report when the store is ready.",
                    next.host_turn_ref,
                ))
            }
            // An identity collision is told as such: this report was
            // rejected unapplied because an earlier, different operation
            // holds its key; details remain in the retained report, and that
            // earlier operation is not known.
            EngramRuntimeObservationDelivery::Refused { code, .. }
                if code == ENGRAM_IDEMPOTENCY_CONFLICT_CODE =>
            {
                Some(format!(
                    "Engram rejected the observation of the runtime-started turn as an identity collision ({code}): \
                     an earlier, different operation already holds its key. This report was not recorded \
                     and is not sent again; the earlier operation is not known. Its checks remain uncredited."
                ))
            }
            EngramRuntimeObservationDelivery::Refused { code, .. } => Some(format!(
                "Engram refused the observation of the runtime-started turn ({}). Its checks remain uncredited.",
                runtime_observation_notice_code(code)
            )),
            // A bounded replay that never got a certain answer leaves the
            // outcome open: Engram may have recorded any of its attempts.
            EngramRuntimeObservationDelivery::LocalFailure { code, .. }
                if code == "runtime_observation_retry_exhausted" =>
            {
                Some(format!(
                    "Whether Engram recorded the observation of the runtime-started turn is unresolved ({code}). \
                     The request is kept and not sent again; read the item's observations before deciding. Its checks remain uncredited."
                ))
            }
            EngramRuntimeObservationDelivery::LocalFailure { code, .. }
                if code == "legacy_source_input_retired" =>
            {
                Some(format!(
                    "The retained observation has a revision-only source input and is retired locally ({code}). \
                     It is kept and not sent again; any earlier Engram outcome is unchanged and may be unknown. \
                     Read the item's observations before deciding. Its checks remain uncredited."
                ))
            }
            EngramRuntimeObservationDelivery::LocalFailure { code, .. }
                if code == "store_open_refused" =>
            {
                Some(
                    "Engram could not open or resolve its store (store_open_refused). The retained request has stopped retrying. Check Engram readiness and inspect the item's observations for any earlier result.".to_owned(),
                )
            }
            EngramRuntimeObservationDelivery::LocalFailure { code, .. } => Some(format!(
                "Runtime-started turn not reported to Engram ({}). Its checks remain uncredited.",
                runtime_observation_notice_code(code)
            )),
            _ => None,
        };
        let baseline = engram_recorded_closing_baseline(
            &inner.sessions[index],
            expected,
            &next,
            envelope_index,
        );
        let settled_turn_ref = next.host_turn_ref.clone();
        let original_for_continuation_rollback = (!inner.sessions[index]
            .engram
            .named_root_continuations
            .is_empty())
        .then(|| inner.sessions[index].clone());
        let record = &mut inner.sessions[index];
        record.engram.unadmitted_reports[position] = next;
        engram_evict_discharged_reports(&mut record.engram.unadmitted_reports);
        if let Some(baseline) = baseline {
            record.engram.runtime_checkpoint = Some(baseline);
        }
        let continuation_released =
            engram_has_settled_named_root_continuation_wait(record, &settled_turn_ref);
        let message = diagnostic.map(|text| Message::Text {
            attachments: Vec::new(),
            id: inner.next_message_id(),
            timestamp: stamp_now(),
            author: Author::System,
            text,
            expanded_text: None,
            source: None,
        });
        let event = message.map(|message| {
            let record = &mut inner.sessions[index];
            let message_index = push_message_on_record(record, message.clone());
            let session_seq = record.next_body_delta_seq(message.id());
            (
                message,
                global_message_index(record, message_index),
                session_message_count(record),
                record.session.preview.clone(),
                record.session.status,
                record.mutation_stamp,
                session_seq,
            )
        });
        inner.stamp_session_at_index(index);
        let persist_result = if let Some((
            message,
            message_index,
            message_count,
            preview,
            status,
            stamp,
            session_seq,
        )) = event
        {
            self.commit_persisted_session_delta_locked(&mut inner, session_id)
                .map(|revision| {
                    self.publish_delta_locked(
                        &inner,
                        DeltaEvent::MessageCreated {
                            revision,
                            session_id: session_id.to_owned(),
                            message_id: message.id().to_owned(),
                            message_index,
                            message_count,
                            message,
                            preview,
                            status,
                            session_queue: None,
                            session_mutation_stamp: Some(stamp),
                            session_seq: Some(session_seq),
                            body_seq_epoch: Some(self.server_instance_id.clone()),
                        },
                    );
                })
        } else {
            self.persist_session_internal_locked(&inner, session_id)
        };
        if let Err(error) = persist_result {
            if let Some(original) = original_for_continuation_rollback {
                // Keep any awaited report unsettled in memory across non-final
                // and final envelopes so the worker retries both durability and
                // the dependent continuation wake.
                inner.sessions[index] = original;
                inner.stamp_session_at_index(index);
            }
            return Err(error);
        }
        let ready_for_session = inner.boot_queue_predecessors_ready_for_session(session_id);
        if !ready_for_session && continuation_released {
            inner
                .engram_post_naming_boot_wakes
                .insert(session_id.to_owned());
        }
        let wake_continuation = continuation_released && ready_for_session;
        drop(inner);
        drop(_install);
        if wake_continuation {
            self.dispatch_after_named_predecessor_settlement(session_id);
        }
        Ok(())
    }

    pub(crate) fn resume_runtime_observation_reports(&self) {
        let sessions = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .sessions
                .iter()
                .filter(|record| {
                    record
                        .engram
                        .unadmitted_closing_jobs
                        .iter()
                        .any(|job| job.terminal_failure.is_none())
                        || record
                            .engram
                            .unadmitted_reports
                            .iter()
                            .any(|report| !report.is_settled())
                })
                .map(|record| record.session.id.clone())
                .collect::<Vec<_>>()
        };
        for session in sessions {
            self.start_runtime_observation_worker(&session);
        }
    }

    #[cfg(test)]
    pub(crate) fn resume_ready_named_root_continuations_after_boot(&self) {
        let deferred_ordinary_sessions =
            self.release_boot_queue_predecessors_and_wake_continuations();
        self.dispatch_boot_deferred_ordinary_wakes(deferred_ordinary_sessions, &HashSet::new());
    }

    pub(crate) fn spawn_named_root_continuation_boot_wake(&self, session_id: &str) -> bool {
        let state = self.clone();
        let session_for_observer = session_id.to_owned();
        if let Err(error) =
            self.capture_lifetime
                .spawn_observer("termal-named-root-continuation-boot", move || {
                    state.dispatch_after_named_predecessor_settlement(&session_for_observer);
                })
        {
            eprintln!("engram> named-root continuation boot wake failed: {error}");
            false
        } else {
            true
        }
    }

    pub(crate) fn release_boot_queue_predecessors_and_wake_continuations(
        &self,
    ) -> BTreeMap<String, Vec<BootDeferredOrdinaryWake>> {
        let (continuation_sessions, deferred_ordinary, claimed_wait_tokens) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            inner.boot_queue_predecessors_ready = true;
            let mut deferred_post_naming = std::collections::BTreeSet::new();
            let mut retained_post_naming = std::collections::BTreeSet::new();
            for session_id in std::mem::take(&mut inner.engram_post_naming_boot_wakes) {
                if inner.boot_queue_predecessors_ready_for_session(&session_id) {
                    deferred_post_naming.insert(session_id);
                } else {
                    retained_post_naming.insert(session_id);
                }
            }
            inner.engram_post_naming_boot_wakes = retained_post_naming;

            let mut deferred_ordinary = BTreeMap::new();
            let mut retained_ordinary = BTreeMap::new();
            for (session_id, wakes) in std::mem::take(&mut inner.boot_deferred_ordinary_wakes) {
                if inner.boot_queue_predecessors_ready_for_session(&session_id) {
                    deferred_ordinary.insert(session_id, wakes);
                } else {
                    retained_ordinary.insert(session_id, wakes);
                }
            }
            inner.boot_deferred_ordinary_wakes = retained_ordinary;

            // Atomically transfer live unsent wait-predecessor visibility from
            // `boot_deferred_ordinary_wakes` onto exact
            // `in_flight_wait_behind_predecessor_wakes` tokens under this same
            // `StateInner` lock so a separate refresh racing boot release sees
            // zero visibility gap, while RAII guards release each token when
            // its deferred entry finishes, is discarded, errors, or unwinds.
            let claimed_wait_tokens =
                claim_boot_deferred_in_flight_wait_tokens_locked(&mut inner, &deferred_ordinary);
            let mut continuation_sessions = Vec::new();
            let mut suppressed_continuations = Vec::new();
            for record in &inner.sessions {
                if !inner.boot_queue_predecessors_ready_for_session(&record.session.id) {
                    continue;
                }
                let had_post_naming = deferred_post_naming.contains(&record.session.id);
                let wants_continuation = !ordinary_queue_dispatch_is_held(&inner, record, false)
                    && (engram_has_ready_named_root_continuation_for_boot(record)
                        || (!record.queued_prompts.is_empty() && had_post_naming));
                if !wants_continuation {
                    continue;
                }
                let human_send_owns_human_head = deferred_ordinary
                    .get(&record.session.id)
                    .is_some_and(|wakes| {
                        wakes.iter().any(|wake| {
                            boot_deferred_human_send_can_reach_human_head_locked(
                                &inner, record, wake,
                            )
                        })
                    });
                if human_send_owns_human_head {
                    suppressed_continuations.push((record.session.id.clone(), had_post_naming));
                } else {
                    continuation_sessions.push(record.session.id.clone());
                }
            }
            for (session_id, had_post_naming_wake) in suppressed_continuations {
                let entries = deferred_ordinary.entry(session_id).or_default();
                if let Some(BootDeferredOrdinaryWake::PostNamingContinuation {
                    had_post_naming_wake: existing,
                }) = entries.iter_mut().find(|entry| {
                    matches!(
                        entry,
                        BootDeferredOrdinaryWake::PostNamingContinuation { .. }
                    )
                }) {
                    *existing |= had_post_naming_wake;
                } else {
                    entries.push(BootDeferredOrdinaryWake::PostNamingContinuation {
                        had_post_naming_wake,
                    });
                }
            }
            (
                continuation_sessions,
                deferred_ordinary,
                claimed_wait_tokens,
            )
        };
        self.finish_boot_predecessor_release(
            continuation_sessions,
            deferred_ordinary,
            claimed_wait_tokens,
        )
    }

    /// Atomically clears one session's failed-boot-mailbox hold after its
    /// `AllUnreadAfterBoot` retry succeeds and transfers only that session's
    /// deferred wakes and continuation activations, without repeating global
    /// boot or touching unaffected sessions.
    pub(crate) fn release_boot_queue_predecessors_for_session(
        &self,
        session_id: &str,
    ) -> BTreeMap<String, Vec<BootDeferredOrdinaryWake>> {
        let (continuation_sessions, deferred_ordinary, claimed_wait_tokens) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .boot_mailbox_recovery_failed_sessions
                .remove(session_id);
            if !inner.boot_queue_predecessors_ready {
                return BTreeMap::new();
            }
            let had_post_naming = inner.engram_post_naming_boot_wakes.remove(session_id);
            let mut deferred_ordinary = BTreeMap::new();
            if let Some(wakes) = inner.boot_deferred_ordinary_wakes.remove(session_id) {
                deferred_ordinary.insert(session_id.to_owned(), wakes);
            }
            let claimed_wait_tokens =
                claim_boot_deferred_in_flight_wait_tokens_locked(&mut inner, &deferred_ordinary);
            let mut continuation_sessions = Vec::new();
            let mut suppressed_continuations = Vec::new();
            if let Some(index) = inner.indexed_session(session_id) {
                let record = &inner.sessions[index];
                let wants_continuation = !ordinary_queue_dispatch_is_held(&inner, record, false)
                    && (engram_has_ready_named_root_continuation_for_boot(record)
                        || (!record.queued_prompts.is_empty() && had_post_naming));
                if wants_continuation {
                    let human_send_owns_human_head = deferred_ordinary
                        .get(&record.session.id)
                        .is_some_and(|wakes| {
                            wakes.iter().any(|wake| {
                                boot_deferred_human_send_can_reach_human_head_locked(
                                    &inner, record, wake,
                                )
                            })
                        });
                    if human_send_owns_human_head {
                        suppressed_continuations.push((record.session.id.clone(), had_post_naming));
                    } else {
                        continuation_sessions.push(record.session.id.clone());
                    }
                }
            }
            for (sid, had_post_naming_wake) in suppressed_continuations {
                let entries = deferred_ordinary.entry(sid).or_default();
                if let Some(BootDeferredOrdinaryWake::PostNamingContinuation {
                    had_post_naming_wake: existing,
                }) = entries.iter_mut().find(|entry| {
                    matches!(
                        entry,
                        BootDeferredOrdinaryWake::PostNamingContinuation { .. }
                    )
                }) {
                    *existing |= had_post_naming_wake;
                } else {
                    entries.push(BootDeferredOrdinaryWake::PostNamingContinuation {
                        had_post_naming_wake,
                    });
                }
            }
            (
                continuation_sessions,
                deferred_ordinary,
                claimed_wait_tokens,
            )
        };
        self.finish_boot_predecessor_release(
            continuation_sessions,
            deferred_ordinary,
            claimed_wait_tokens,
        )
    }

    fn finish_boot_predecessor_release(
        &self,
        continuation_sessions: Vec<String>,
        mut deferred_ordinary: BTreeMap<String, Vec<BootDeferredOrdinaryWake>>,
        claimed_wait_tokens: Vec<(String, usize, String, u64)>,
    ) -> BTreeMap<String, Vec<BootDeferredOrdinaryWake>> {
        attach_boot_deferred_in_flight_wait_guards(
            self,
            &mut deferred_ordinary,
            claimed_wait_tokens,
        );
        let mut spawned_continuations = HashSet::new();
        for session in continuation_sessions {
            if self.spawn_named_root_continuation_boot_wake(&session) {
                spawned_continuations.insert(session);
            }
        }
        // Only suppress unowned Automatic entries for sessions whose
        // continuation wake actually spawned; keep owner-bound entries (such as
        // explicit HumanSend, Owned waits, MailboxRelay, FederationWake) and
        // any session where observer spawning failed so they safely replay
        // (and become no-ops if a continuation already started a turn).
        deferred_ordinary
            .into_iter()
            .filter_map(|(session_id, wakes)| {
                let retained: Vec<_> = if spawned_continuations.contains(&session_id) {
                    wakes
                        .into_iter()
                        .filter(|wake| !matches!(wake, BootDeferredOrdinaryWake::Automatic { .. }))
                        .collect()
                } else {
                    wakes
                };
                (!retained.is_empty()).then_some((session_id, retained))
            })
            .collect()
    }
}

#[cfg(test)]
mod drop_recovery_tests {
    use super::*;

    #[test]
    fn engram_runtime_observation_wake_drop_recovers_poisoned_mutex() {
        let lifetime = EngramRuntimeObservationLifetime::default();
        let wake = lifetime.register_worker("session-target");
        assert!(
            lifetime
                .worker_wakes
                .lock()
                .unwrap()
                .contains_key("session-target")
        );
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = lifetime.worker_wakes.lock().unwrap();
            panic!("poison observation wakes mutex");
        }));
        assert!(poisoned.is_err());

        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _wake = wake;
            panic!("outer unwind");
        }));
        assert!(unwind.is_err());
        assert!(
            !lifetime
                .worker_wakes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key("session-target")
        );
    }
}
