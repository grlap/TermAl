// Owns startup/reconfiguration of per-peer federation workers and their handles.
// Does not mutate enrollment, start satellite hosts or expose local APIs.
// New composition, started from run_server in src/main.rs; not an executor-proxy refactor.

use crate::engram::remote_verification::CausalTestCompletionRecovery;
use crate::federation::diagnostics::FederationWorkerReporter;
use crate::federation::executor::{
    FederationExecutorActivationWorker, FederationExecutorRecovery,
    FederationExecutorSenderRecovery, FederationExecutorWakeDrain, FederationExecutorWakeSignal,
};
use crate::federation::link::{FederationBackoff, FederationChannel, FederationTransportBasis};
use crate::federation::mailbox::FederationMailboxWakeWorker;
use crate::federation::rpc::FederationRpcClient;
use crate::federation::runtime::peer::federation_serve_peer;
use crate::federation::runtime::recovery::FederationDurabilityRecovery;
use crate::federation::runtime::runtime_io::{FederationAttemptState, FederationRuntimeIo};
use crate::federation::ssh::FederationOsAccount;
use crate::mailbox_relay::MailboxRelayWakeWorker;
use crate::state::AppState;
use crate::test_run::RemoteTestRunWaitRecovery;
use crate::wire::ApiErrorKind;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(crate) struct FederationPeerHandle {
    pub(crate) channel: FederationChannel,
    // Consumed by later federation RPC slices; the production monitor uses
    // this same client and the lifecycle tests exercise this exported handle.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) rpc: FederationRpcClient,
}

pub(crate) type FederationPeerHandles = Arc<Mutex<HashMap<String, Arc<FederationPeerHandle>>>>;
pub(crate) type FederationQuarantinedPeers = Arc<Mutex<HashSet<String>>>;

impl AppState {
    pub(crate) fn federation_peer_handle(&self, host: &str) -> Option<Arc<FederationPeerHandle>> {
        self.federation_peer_handles
            .lock()
            .expect("federation registry mutex poisoned")
            .get(host)
            .cloned()
    }
}

pub(crate) struct FederationWorker {
    pub(crate) basis: Arc<FederationTransportBasis>,
    pub(crate) os: Arc<FederationOsAccount>,
    pub(crate) stop: tokio::sync::watch::Sender<bool>,
    pub(crate) task: tokio::task::JoinHandle<()>,
    pub(crate) joined: bool,
}

impl FederationWorker {
    pub(crate) async fn join(&mut self) {
        if !self.joined {
            if let Err(error) = (&mut self.task).await {
                eprintln!("federation worker failed: {error}");
            }
            self.joined = true;
        }
    }
}

pub(crate) struct FederationRuntime {
    executor_signal: Arc<FederationExecutorWakeSignal>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) peers: FederationPeerHandles,
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) quarantined: FederationQuarantinedPeers,
    pub(crate) stop: tokio::sync::watch::Sender<bool>,
    pub(crate) task: tokio::task::JoinHandle<()>,
}

impl FederationRuntime {
    pub(crate) async fn shutdown(self) {
        self.executor_signal.stop();
        self.stop.send_replace(true);
        if let Err(error) = self.task.await {
            eprintln!("federation supervisor failed during shutdown: {error}");
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn peer(&self, peer_host_id: &str) -> Option<Arc<FederationPeerHandle>> {
        self.peers
            .lock()
            .expect("federation registry mutex poisoned")
            .get(peer_host_id)
            .cloned()
    }
}

pub(crate) fn start_federation_runtime(app: AppState) -> FederationRuntime {
    start_federation_runtime_with_io(app, FederationRuntimeIo::default())
}

pub(crate) fn start_federation_runtime_with_io(
    app: AppState,
    io: FederationRuntimeIo,
) -> FederationRuntime {
    let executor_signal = app.federation_executor_wake_signal.clone();
    let peers = app.federation_peer_handles.clone();
    let quarantined = FederationQuarantinedPeers::default();
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(federation_supervise(
        app,
        peers.clone(),
        quarantined.clone(),
        stop_rx,
        io,
    ));
    FederationRuntime {
        executor_signal,
        peers,
        quarantined,
        stop,
        task,
    }
}

async fn federation_supervise(
    app: AppState,
    peers: FederationPeerHandles,
    quarantined: FederationQuarantinedPeers,
    mut stop: tokio::sync::watch::Receiver<bool>,
    io: FederationRuntimeIo,
) {
    let mut host_stop = app.subscribe_shutdown_signal();
    let mut workers = HashMap::<String, FederationWorker>::new();
    let mut durability = FederationDurabilityRecovery::default();
    let mut executor = FederationExecutorRecovery::default();
    let mut wake_drain = FederationExecutorWakeDrain::default();
    let mut activation = FederationExecutorActivationWorker::default();
    let mut native_wakes = FederationMailboxWakeWorker::default();
    let mut relay_wakes = MailboxRelayWakeWorker::default();
    let mut sender_recovery = FederationExecutorSenderRecovery::default();
    let mut test_waits = RemoteTestRunWaitRecovery::default();
    let mut causal_completions = CausalTestCompletionRecovery::default();
    loop {
        if *stop.borrow()
            || *host_stop.borrow()
            || app.federation_executor_wake_signal.is_stopping()
        {
            break;
        }
        durability.tick(&app);
        // Even a removed/reconfigured peer keeps its original operation until
        // it has returned and the exact child is reaped. Retry returned errors
        // here, never alongside a running start/kill/wait.
        for (id, worker) in &workers {
            worker.os.tick();
            if !worker.os.pending() {
                quarantined
                    .lock()
                    .expect("federation quarantine mutex poisoned")
                    .remove(id);
            }
        }
        executor.tick(&app).await;
        wake_drain.tick(&app);
        activation.tick(&app, true).await;
        native_wakes.tick(&app, true).await;
        relay_wakes.tick(&app, true).await;
        sender_recovery.tick(&app).await;
        test_waits.tick(&app, true).await;
        causal_completions.tick(&app, true).await;
        if app.federation_executor_wake_signal.is_stopping() {
            break;
        }
        // The snapshot API releases StateInner before returning. Disabled and
        // standalone settings return no peers: no bind, secret lookup or SSH.
        let snapshots = match app.federation_peer_snapshots() {
            Ok(snapshots) => snapshots,
            Err(error) => {
                eprintln!("federation configuration unavailable: {}", error.message);
                // A failed authoritative read is not an empty registry. In
                // particular, a pending durability fence must not tear down
                // a healthy channel and invalidate verification in a loop.
                if federation_wait_supervisor_tick(
                    &app,
                    &mut wake_drain,
                    &mut activation,
                    &mut native_wakes,
                    &mut relay_wakes,
                    &mut test_waits,
                    &mut causal_completions,
                    &mut stop,
                    &mut host_stop,
                    io.reconcile_interval,
                )
                .await
                {
                    break;
                }
                continue;
            }
        };
        let desired: HashMap<_, _> = snapshots
            .into_iter()
            .filter(|snapshot| {
                !quarantined
                    .lock()
                    .expect("federation quarantine mutex poisoned")
                    .contains(&snapshot.peer.host_id)
            })
            .map(|snapshot| (snapshot.peer.host_id.clone(), snapshot))
            .collect();
        #[cfg(test)]
        (io.reconciled)(desired.len());
        let removed: Vec<_> = workers
            .iter()
            .filter(|(id, worker)| {
                // Detached connection completion owns this marker even after
                // the caller or peer handle is gone. Check before task state.
                if worker.basis.is_settling() || worker.os.pending() {
                    return false;
                }
                if worker.joined || worker.task.is_finished() {
                    return true;
                }
                let channel = peers
                    .lock()
                    .expect("federation registry mutex poisoned")
                    .get(*id)
                    .map(|peer| peer.channel.clone());
                let basis = worker
                    .basis
                    .read()
                    .expect("federation basis lock poisoned")
                    .clone();
                // An own durable connection commit may be visible at M1 just
                // before its exact returned basis is installed here. Admission
                // remains fenced; let that serialized transition settle.
                let connecting = channel
                    .as_ref()
                    .is_some_and(|channel| channel.opening.try_lock().is_err());
                if connecting
                    || desired
                        .get(*id)
                        .is_some_and(|next| basis.same_transport_as(next))
                {
                    return false;
                }
                // The enumerated desired cut can also PRECEDE our own commit.
                // Keep only a channel that M1 validates NOW for its exact UUID;
                // never refresh from the stale enumeration or adopt a config.
                !channel
                    .as_ref()
                    .is_some_and(|channel| channel.current_authority_checked(false).is_ok())
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in &removed {
            if let Some(worker) = workers.get(id) {
                worker.stop.send_replace(true);
            }
        }
        for id in removed {
            if let Some(worker) = workers.get_mut(&id) {
                worker.join().await;
                // A read can acquire its guard AFTER the removal cut but
                // BEFORE observing stop. Keep this joined worker as the
                // replacement fence until its detached operation settles.
                if worker.basis.is_settling() || worker.os.pending() {
                    continue;
                }
                workers.remove(&id);
                peers
                    .lock()
                    .expect("federation registry mutex poisoned")
                    .remove(&id);
            }
        }
        for (id, snapshot) in desired {
            if app.federation_executor_wake_signal.is_stopping() {
                break;
            }
            if workers.contains_key(&id) {
                continue;
            }
            let (peer_stop, peer_stop_rx) = tokio::sync::watch::channel(false);
            let basis = Arc::new(FederationTransportBasis::new(snapshot));
            let os = Arc::new(FederationOsAccount::default());
            let task = tokio::spawn(federation_run_peer(
                app.clone(),
                basis.clone(),
                os.clone(),
                peers.clone(),
                quarantined.clone(),
                peer_stop_rx,
                io.clone(),
            ));
            workers.insert(
                id,
                FederationWorker {
                    basis,
                    os,
                    stop: peer_stop,
                    task,
                    joined: false,
                },
            );
        }
        if federation_wait_supervisor_tick(
            &app,
            &mut wake_drain,
            &mut activation,
            &mut native_wakes,
            &mut relay_wakes,
            &mut test_waits,
            &mut causal_completions,
            &mut stop,
            &mut host_stop,
            io.reconcile_interval,
        )
        .await
        {
            break;
        }
    }
    app.federation_executor_wake_signal.stop();
    causal_completions.shutdown().await;
    test_waits.shutdown().await;
    relay_wakes.shutdown().await;
    native_wakes.shutdown().await;
    wake_drain.shutdown().await;
    #[cfg(test)]
    app.federation_executor_wake_signal.observe("drainJoined");
    activation.shutdown(&app).await;
    #[cfg(test)]
    app.federation_executor_wake_signal
        .observe("activationJoined");
    executor.shutdown().await;
    #[cfg(test)]
    app.federation_executor_wake_signal
        .observe("receiverRecoveryJoined");
    sender_recovery.shutdown().await;
    #[cfg(test)]
    app.federation_executor_wake_signal
        .observe("senderRecoveryJoined");
    durability.shutdown().await;
    #[cfg(test)]
    app.federation_executor_wake_signal
        .observe("durabilityRecoveryJoined");
    // Reap every old worker before the runtime reports shutdown complete.
    for worker in workers.values() {
        worker.stop.send_replace(true);
    }
    for (_, mut worker) in workers {
        // Join each task once, never the uninterruptible credential thread.
        worker.join().await;
    }
    peers
        .lock()
        .expect("federation registry mutex poisoned")
        .clear();
    app.federation_executor_wake_signal.join_receives().await;
    // A late COMMIT callback captured only dormant intent. All callback/job
    // owners are joined before pending credits are released at boot shutdown.
    app.federation_executor_wake_signal
        .activation_work
        .lock()
        .expect("activation work mutex poisoned")
        .clear();
    #[cfg(test)]
    app.federation_executor_wake_signal
        .observe("supervisorJoined");
}

// Wake traffic runs the one bounded drain owner, not the registry reconciler,
// journal-recovery scan, or any global queue resume. Kicks never reset the
// periodic fallback deadline. A generation retains an append during a batch.
pub(crate) async fn federation_wait_supervisor_tick(
    app: &AppState,
    drain: &mut FederationExecutorWakeDrain,
    activation: &mut FederationExecutorActivationWorker,
    native_wakes: &mut FederationMailboxWakeWorker,
    relay_wakes: &mut MailboxRelayWakeWorker,
    test_waits: &mut RemoteTestRunWaitRecovery,
    causal_completions: &mut CausalTestCompletionRecovery,
    stop: &mut tokio::sync::watch::Receiver<bool>,
    host_stop: &mut tokio::sync::watch::Receiver<bool>,
    interval: Duration,
) -> bool {
    let timer = tokio::time::sleep(interval);
    tokio::pin!(timer);
    loop {
        tokio::select! {
            _ = federation_wait_stop(stop) => return true,
            _ = federation_wait_stop(host_stop) => return true,
            _ = &mut timer => return false,
            _ = app.federation_executor_wake_signal.notify.notified() => {
                drain.tick_inner(app, false);
                activation.tick(app, false).await;
                native_wakes.tick(app, false).await;
                relay_wakes.tick(app, false).await;
                test_waits.tick(app, false).await;
                causal_completions.tick(app, false).await;
            },
        }
    }
}

async fn federation_run_peer(
    app: AppState,
    basis: Arc<FederationTransportBasis>,
    os: Arc<FederationOsAccount>,
    peers: FederationPeerHandles,
    quarantined: FederationQuarantinedPeers,
    mut stop: tokio::sync::watch::Receiver<bool>,
    io: FederationRuntimeIo,
) {
    let mut retry = FederationBackoff::default();
    let mut attempt = FederationAttemptState {
        os,
        ..Default::default()
    };
    attempt.reporter = Some(FederationWorkerReporter::new(app.clone(), basis.clone()));
    loop {
        if *stop.borrow() {
            return;
        }
        if basis.is_settling() {
            if let Some(reporter) = &attempt.reporter {
                reporter.stage("credentialSettlement");
            }
            tokio::select! {
                _ = federation_wait_stop(&mut stop) => return,
                _ = tokio::time::sleep(io.reconcile_interval) => {}
            }
            continue;
        }
        let expected = basis
            .read()
            .expect("federation basis lock poisoned")
            .clone();
        attempt.failure_stage = None;
        attempt.failure_io_kind = None;
        if let Some(reporter) = &mut attempt.reporter {
            reporter.begin();
        }
        let result = match app.federation_reconnect_snapshot(&expected) {
            Ok(snapshot) => {
                federation_serve_peer(
                    &app,
                    &snapshot,
                    basis.clone(),
                    &peers,
                    &mut stop,
                    &mut retry,
                    &mut attempt,
                    &io,
                )
                .await
            }
            Err(error) => Err(error),
        };
        #[cfg(test)]
        let mut reported = false;
        if let Err(ref error) = result {
            if let Some(reporter) = &attempt.reporter {
                reporter.record_failure(
                    attempt.failure_stage.take(),
                    error.status.as_u16(),
                    attempt.failure_io_kind.take(),
                );
            }
            // Do not log request bodies, raw SSH stderr, secret references or
            // externally supplied error bodies. Typed status is sufficient.
            eprintln!(
                "federation peer {} unavailable ({})",
                expected.peer.host_id, error.status
            );
            let cleanup_unknown =
                matches!(error.kind, Some(ApiErrorKind::FederationSshCleanupUnknown));
            if cleanup_unknown || attempt.os.pending() {
                if let Some(reporter) = &attempt.reporter {
                    reporter.stage("runtimeQuarantine");
                }
                quarantined
                    .lock()
                    .expect("federation quarantine mutex poisoned")
                    .insert(expected.peer.host_id.clone());
                eprintln!(
                    "federation peer {} recovery pending: retaining owned OS operation",
                    expected.peer.host_id
                );
                #[cfg(test)]
                {
                    (io.attempt_finished)(&result);
                    reported = true;
                }
            }
            while attempt.os.pending() {
                attempt.os.tick();
                if !attempt.os.pending() {
                    break;
                }
                if let Some(reporter) = &attempt.reporter {
                    reporter.stage(attempt.os.stage());
                }
                tokio::select! {
                    _ = federation_wait_stop(&mut stop) => return,
                    _ = tokio::time::sleep(io.reconcile_interval) => {},
                }
            }
            quarantined
                .lock()
                .expect("federation quarantine mutex poisoned")
                .remove(&expected.peer.host_id);
            if attempt.material_changed {
                if let Some(reporter) = &attempt.reporter {
                    reporter.stage("materialChanged");
                }
                eprintln!(
                    "federation peer {} paused: enrolled credential material changed",
                    expected.peer.host_id
                );
                #[cfg(test)]
                if !reported {
                    (io.attempt_finished)(&result);
                }
                // Only locally proven hard fences park. Remote 409/403 and
                // temporary durability holds remain bounded retry outcomes.
                federation_wait_stop(&mut stop).await;
                return;
            }
        }
        if *stop.borrow() {
            #[cfg(test)]
            if result.is_err() && !reported {
                (io.attempt_finished)(&result);
            }
            return;
        }
        let delay = retry.next_delay();
        retry.record_failure();
        if let Some(reporter) = &attempt.reporter {
            reporter.retry(delay);
        }
        #[cfg(test)]
        if result.is_err() && !reported {
            (io.attempt_finished)(&result);
        }
        #[cfg(test)]
        if let Some(gate) = &io.retry_gate {
            tokio::select! {
                _ = federation_wait_stop(&mut stop) => return,
                _ = gate.notified() => {}
            }
            continue;
        }
        tokio::select! {
            _ = federation_wait_stop(&mut stop) => return,
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

pub(crate) async fn federation_wait_stop(stop: &mut tokio::sync::watch::Receiver<bool>) {
    loop {
        if *stop.borrow_and_update() {
            return;
        }
        if stop.changed().await.is_err() {
            return;
        }
    }
}
