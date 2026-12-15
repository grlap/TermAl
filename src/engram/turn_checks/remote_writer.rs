//! Peer evidence for the SSH child that owns a healthy remote route, plus
//! bounded off-lock local path probing for remote proxy workdirs.
//! Socket and interface inspection runs outside application state locks.

use crate::engram::check::{engram_network_path, engram_path_key, engram_worktree_root};
use crate::engram::turn_checks::carried::{
    EngramCarriedFencePlan, EngramWriterAct, engram_apply_carried_fence_plan,
    engram_build_carried_fence_plan, engram_build_carried_fence_plan_for_who,
};
use crate::engram::turn_checks::claude_interference::engram_session_may_write_cached;
use crate::engram::turn_checks::lifecycle::{
    engram_apply_active_overlap_reasons, engram_collect_active_overlap_reasons,
    engram_mark_checks_overlapped_by, engram_remote_connection_proves_elsewhere,
    engram_worktrees_may_hold, engram_writer_worktrees,
};
use crate::remote::{RemoteConnection, RemoteRegistry};
use crate::state::{AppState, SessionRecord, StateInner};
#[cfg(any(windows, test))]
use std::collections::VecDeque;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
#[cfg(any(target_os = "linux", test))]
use std::net::Ipv6Addr;
use std::net::SocketAddr;
#[cfg(any(windows, target_os = "linux", test))]
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak, mpsc};
#[cfg(all(windows, not(test)))]
use std::sync::{Condvar, Mutex};
#[cfg(all(windows, not(test)))]
use std::time::Duration as DiagnosticsDuration;
#[cfg(not(test))]
use std::time::{Duration, Instant};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ProxyWorktree {
    Local(String),
    Outside,
    Inconclusive,
}

#[cfg(not(test))]
const PROXY_PATH_PROBE_BUDGET: Duration = Duration::from_millis(150);
pub(crate) const MAX_PROXY_PATH_PROBES: usize = 8;
#[cfg(not(test))]
static ACTIVE_PROXY_PATH_PROBES: std::sync::LazyLock<Arc<AtomicUsize>> =
    std::sync::LazyLock::new(|| Arc::new(AtomicUsize::new(0)));

struct ProxyPathProbeSlot {
    active_probes: Arc<AtomicUsize>,
}

impl Drop for ProxyPathProbeSlot {
    fn drop(&mut self) {
        self.active_probes.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Limits the wait for the whole batch. A stalled volume retains its worker
/// slot until the OS call returns. Callers treat missing results as unknown.
pub(crate) fn probe_proxy_worktrees(paths: HashSet<String>) -> HashMap<String, ProxyWorktree> {
    #[cfg(not(test))]
    {
        let deadline = Instant::now() + PROXY_PATH_PROBE_BUDGET;
        probe_proxy_worktrees_with_deadline(
            paths,
            ACTIVE_PROXY_PATH_PROBES.clone(),
            move |receiver| {
                let remaining = deadline.checked_duration_since(Instant::now())?;
                receiver.recv_timeout(remaining).ok()
            },
            move || Instant::now() >= deadline,
            probe_proxy_worktree,
        )
    }
    #[cfg(test)]
    {
        // Under cfg(test), avoid depending on the 150 ms production wall clock
        // or process-global probe slots across parallel tests; only the shared
        // deadlock guard bounds completion. Dedicated worker tests exercise
        // `probe_proxy_worktrees_with_deadline` directly with explicit expiry.
        probe_proxy_worktrees_with_deadline(
            paths,
            Arc::new(AtomicUsize::new(0)),
            |receiver| {
                receiver
                    .recv_timeout(crate::session::TEST_PHASE_DEADLOCK_GUARD)
                    .ok()
            },
            || false,
            probe_proxy_worktree,
        )
    }
}

pub(crate) fn probe_proxy_worktrees_with_deadline(
    paths: HashSet<String>,
    active_probes: Arc<AtomicUsize>,
    mut wait_next: impl FnMut(
        &mpsc::Receiver<(String, ProxyWorktree)>,
    ) -> Option<(String, ProxyWorktree)>,
    worker_expired: impl Fn() -> bool + Send + 'static,
    lookup: impl Fn(&Path) -> ProxyWorktree + Send + 'static,
) -> HashMap<String, ProxyWorktree> {
    if paths.is_empty()
        || active_probes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |active| {
                (active < MAX_PROXY_PATH_PROBES).then_some(active + 1)
            })
            .is_err()
    {
        return HashMap::new();
    }
    let slot = ProxyPathProbeSlot { active_probes };
    let (sender, receiver) = mpsc::channel();
    if std::thread::Builder::new()
        .name("engram-proxy-worktrees".to_owned())
        .spawn(move || {
            let _slot = slot;
            for path in paths {
                if worker_expired() {
                    break;
                }
                let result = lookup(Path::new(&path));
                if sender.send((path, result)).is_err() {
                    break;
                }
            }
        })
        .is_err()
    {
        return HashMap::new();
    }
    let mut results = HashMap::new();
    while let Some((path, result)) = wait_next(&receiver) {
        results.insert(path, result);
    }
    results
}

/// Detects WSL (`/mnt/<drive>/...`), Cygwin (`/cygdrive/<drive>/...`), and
/// MSYS (`/c/...`) spellings on Windows so a local guest writing the Windows
/// host's own drive is never classified as `Outside`.
#[cfg(any(windows, test))]
fn is_windows_mounted_posix_path(path: &str) -> bool {
    let trimmed = path.trim();
    let Some(rest) = trimmed.strip_prefix('/') else {
        return false;
    };
    let rest = rest
        .strip_prefix("mnt/")
        .or_else(|| rest.strip_prefix("cygdrive/"))
        .unwrap_or(rest);
    let bytes = rest.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && (bytes.len() == 1 || bytes[1] == b'/' || bytes[1] == b'\\')
}

fn probe_proxy_worktree(workdir: &Path) -> ProxyWorktree {
    let lossy = workdir.to_string_lossy();
    if engram_network_path(&lossy) {
        return ProxyWorktree::Inconclusive;
    }
    if !workdir.is_absolute() {
        #[cfg(windows)]
        if is_windows_mounted_posix_path(&lossy) {
            return ProxyWorktree::Inconclusive;
        }
        // A foreign-format path cannot be rooted at the Central process cwd.
        return ProxyWorktree::Outside;
    }
    for ancestor in workdir.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return ProxyWorktree::Inconclusive,
            Ok(_) => {}
        }
        let Ok(rooted) = fs::canonicalize(ancestor) else {
            return ProxyWorktree::Inconclusive;
        };
        if engram_network_path(&rooted.to_string_lossy()) {
            return ProxyWorktree::Inconclusive;
        }
        for path in rooted.ancestors() {
            match fs::symlink_metadata(path.join(".git")) {
                Ok(_) => return ProxyWorktree::Local(engram_path_key(path)),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return ProxyWorktree::Inconclusive,
            }
        }
        return ProxyWorktree::Outside;
    }
    // No ancestor was accessible, for example an unavailable drive.
    ProxyWorktree::Inconclusive
}

/// Whether the admitted child owns one established outward TCP socket
/// matching the endpoint of OpenSSH's direct connection,
/// with a peer on the configured SSH port and an address foreign to this
/// host. Missing evidence leaves the proxy a possible writer here.
pub(crate) fn has_direct_foreign_peer(
    child_pid: u32,
    forward_port: u16,
    ssh_port: u16,
    direct_peer: Option<SocketAddr>,
) -> bool {
    #[cfg(windows)]
    {
        tcp_connections().is_some_and(|connections| {
            direct_foreign_peer(
                &connections,
                child_pid,
                forward_port,
                ssh_port,
                direct_peer,
                address_may_be_local,
            )
        })
    }
    #[cfg(not(windows))]
    {
        let _ = (child_pid, forward_port, ssh_port, direct_peer);
        false
    }
}

/// OpenSSH logs the numeric endpoint when attempting a direct connect and
/// acknowledges the successful socket before beginning the SSH handshake.
/// A forwarded socket alone does not supply either of those observations.
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SshStartupPeerStatus {
    Pending,
    Direct(SocketAddr),
    Disqualified,
}

#[cfg(any(windows, test))]
fn direct_ssh_peer_status_from_startup(log: &[u8]) -> SshStartupPeerStatus {
    let Some(end) = log.iter().rposition(|byte| *byte == b'\n') else {
        return SshStartupPeerStatus::Pending;
    };
    let Ok(log) = std::str::from_utf8(&log[..=end]) else {
        return SshStartupPeerStatus::Disqualified;
    };
    let mut attempt = None;
    let mut direct = None;
    for line in log.lines() {
        if line.starts_with("debug1: Executing proxy ") || line.starts_with("debug1: auto-mux:") {
            return SshStartupPeerStatus::Disqualified;
        }
        if let Some(connecting) = line.strip_prefix("debug1: Connecting to ") {
            if direct.is_some() {
                return SshStartupPeerStatus::Disqualified;
            }
            attempt = connecting
                .rsplit_once(" [")
                .and_then(|(_, rest)| rest.split_once("] port "))
                .and_then(|(ip, port)| {
                    Some(SocketAddr::new(
                        ip.parse().ok()?,
                        port.strip_suffix('.')?.parse().ok()?,
                    ))
                });
        }
        if line == "debug1: Connection established." {
            if direct.is_some() {
                return SshStartupPeerStatus::Disqualified;
            }
            let Some(peer) = attempt.take() else {
                return SshStartupPeerStatus::Disqualified;
            };
            direct = Some(peer);
        }
    }
    direct.map_or(SshStartupPeerStatus::Pending, SshStartupPeerStatus::Direct)
}

#[cfg(any(windows, test))]
fn is_ssh_verbose_diagnostic_line(line: &str) -> bool {
    line.starts_with("debug")
        || line.starts_with("Transferred:")
        || line.starts_with("Bytes per second:")
        || line.starts_with("Authenticated to ")
}

#[cfg(any(windows, test))]
fn last_non_debug_line(bytes: &[u8]) -> Option<String> {
    let log = String::from_utf8_lossy(bytes);
    log.lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty() && !is_ssh_verbose_diagnostic_line(line))
        .map(str::to_owned)
}

#[cfg(any(windows, test))]
struct SshStartupLogBuffer {
    prefix: Vec<u8>,
    tail: VecDeque<u8>,
}

#[cfg(any(windows, test))]
impl SshStartupLogBuffer {
    const PREFIX_LIMIT: usize = 32 * 1024;
    const TAIL_LIMIT: usize = 16 * 1024;

    fn new() -> Self {
        Self {
            prefix: Vec::new(),
            tail: VecDeque::new(),
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        let remaining = (Self::PREFIX_LIMIT + 1).saturating_sub(self.prefix.len());
        if remaining > 0 {
            self.prefix
                .extend_from_slice(&bytes[..bytes.len().min(remaining)]);
        }
        if bytes.len() >= Self::TAIL_LIMIT {
            self.tail.clear();
            self.tail.extend(&bytes[bytes.len() - Self::TAIL_LIMIT..]);
        } else {
            let overflow = self
                .tail
                .len()
                .saturating_add(bytes.len())
                .saturating_sub(Self::TAIL_LIMIT);
            if overflow > 0 {
                self.tail.drain(..overflow);
            }
            self.tail.extend(bytes);
        }
    }

    fn direct_peer_status(&self) -> SshStartupPeerStatus {
        if self.prefix.len() > Self::PREFIX_LIMIT {
            return SshStartupPeerStatus::Disqualified;
        }
        direct_ssh_peer_status_from_startup(&self.prefix)
    }

    fn failure_suffix(&self) -> String {
        let (tail_front, tail_back) = self.tail.as_slices();
        let mut tail_bytes = Vec::with_capacity(self.tail.len());
        tail_bytes.extend_from_slice(tail_front);
        tail_bytes.extend_from_slice(tail_back);
        let error = last_non_debug_line(&tail_bytes).or_else(|| last_non_debug_line(&self.prefix));
        match error {
            Some(line) => format!(": {line}"),
            None => String::new(),
        }
    }
}

#[cfg(all(windows, not(test)))]
pub(crate) struct SshStartupDiagnostics {
    state: Arc<(Mutex<(SshStartupLogBuffer, bool)>, Condvar)>,
}

#[cfg(all(windows, not(test)))]
impl SshStartupDiagnostics {
    const EOF_WAIT_LIMIT: DiagnosticsDuration = DiagnosticsDuration::from_millis(250);

    pub(crate) fn drain(mut stderr: std::process::ChildStderr) -> Option<Self> {
        use std::io::Read;

        let state = Arc::new((
            Mutex::new((SshStartupLogBuffer::new(), false)),
            Condvar::new(),
        ));
        let collected = state.clone();
        std::thread::Builder::new()
            .spawn(move || {
                let mut chunk = [0u8; 4096];
                while let Ok(n) = stderr.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    let (lock, _) = &*collected;
                    let mut guard = lock.lock().expect("SSH diagnostics mutex poisoned");
                    guard.0.push(&chunk[..n]);
                }
                let (lock, condvar) = &*collected;
                let mut guard = lock.lock().expect("SSH diagnostics mutex poisoned");
                guard.1 = true;
                condvar.notify_all();
            })
            .ok()?;
        Some(Self { state })
    }

    pub(crate) fn direct_peer_status(&self) -> SshStartupPeerStatus {
        let (lock, _) = &*self.state;
        let Ok(guard) = lock.lock() else {
            return SshStartupPeerStatus::Disqualified;
        };
        match guard.0.direct_peer_status() {
            SshStartupPeerStatus::Pending if guard.1 => SshStartupPeerStatus::Disqualified,
            status => status,
        }
    }

    pub(crate) fn failure_suffix(&self) -> String {
        let (lock, condvar) = &*self.state;
        let Ok(mut guard) = lock.lock() else {
            return String::new();
        };
        if !guard.1 {
            let Ok((waited, _)) =
                condvar.wait_timeout_while(guard, Self::EOF_WAIT_LIMIT, |state| !state.1)
            else {
                return String::new();
            };
            guard = waited;
        }
        guard.0.failure_suffix()
    }
}

/// The last path resolution. A proxy outside local worktrees or with an
/// unknown/unprobed scope carries the connection observed at resolution so the
/// foreign-peer check applies explicitly; an explicit filesystem-lookup
/// `InconclusiveProxy` cannot be overridden by peer proof.
#[derive(Clone, Debug)]
pub(crate) enum EngramWriterWorkdir {
    Worktree(String),
    ProxyOutsideWorktrees(Option<(Weak<RemoteConnection>, Arc<()>)>),
    UnknownProxyScope(Option<(Weak<RemoteConnection>, Arc<()>)>),
    InconclusiveProxy,
}

pub(crate) struct EngramWriterProbe {
    pub(super) index_hint: usize,
    pub(super) session_id: String,
    pub(super) workdir: String,
    pub(super) remote_id: Option<String>,
    pub(super) writer_process: Option<Arc<()>>,
}

impl EngramWriterProbe {
    pub(super) fn from_record(index_hint: usize, record: &SessionRecord) -> Self {
        Self {
            index_hint,
            session_id: record.session.id.clone(),
            workdir: record.session.workdir.clone(),
            remote_id: record.remote_id.clone(),
            writer_process: record.engram.remote_writer_process.clone(),
        }
    }

    pub(super) fn resolve(
        &self,
        remotes: &RemoteRegistry,
        proxy_paths: &HashMap<String, ProxyWorktree>,
    ) -> EngramWriterWorkdir {
        let Some(remote_id) = self.remote_id.as_deref() else {
            return EngramWriterWorkdir::Worktree(engram_worktree_root(Path::new(&self.workdir)));
        };
        let connection = engram_remote_writer_connection(remotes, remote_id);
        if let Some(connection) = connection.as_ref() {
            connection.settle_writer_peer_if_pending();
        }
        resolve_engram_remote_writer_workdir(
            proxy_paths.get(&self.workdir),
            connection.as_ref(),
            self.writer_process.as_ref(),
        )
    }
}

pub(super) fn resolve_engram_remote_writer_workdir(
    worktree: Option<&ProxyWorktree>,
    connection: Option<&Arc<RemoteConnection>>,
    writer_process: Option<&Arc<()>>,
) -> EngramWriterWorkdir {
    let transport = connection
        .zip(writer_process)
        .map(|(connection, process)| (Arc::downgrade(connection), process.clone()));
    match worktree {
        Some(ProxyWorktree::Local(key)) => EngramWriterWorkdir::Worktree(key.clone()),
        Some(ProxyWorktree::Outside) => EngramWriterWorkdir::ProxyOutsideWorktrees(transport),
        Some(ProxyWorktree::Inconclusive) | None => EngramWriterWorkdir::InconclusiveProxy,
    }
}

pub(super) fn engram_remote_writer_connection(
    remotes: &RemoteRegistry,
    remote_id: &str,
) -> Option<Arc<RemoteConnection>> {
    remotes
        .connections
        .lock()
        .expect("remote connections mutex poisoned")
        .get(remote_id)
        .cloned()
}

#[derive(Default)]
pub(crate) struct EngramRemoteWriterWorkdirs {
    pub(super) paths: HashMap<String, EngramWriterWorkdir>,
    pub(crate) writer_process: Option<Arc<()>>,
    pub(super) connection: Option<Weak<RemoteConnection>>,
    /// Atomic foreign-peer proof captured alongside identity and nonblocking
    /// liveness at the locked admission guard so marking never re-races child
    /// exit or replacement.
    pub(super) admitted_foreign_proof: Option<bool>,
    /// True only when the observing frame intentionally discarded path entries
    /// (for example because cached proxy metadata belonged to another SSH
    /// child), so missing path lookups represent a genuinely unknown workdir
    /// rather than an unprobed concrete workdir.
    pub(super) unknown_paths: bool,
}

impl EngramRemoteWriterWorkdirs {
    pub(super) fn transport(&self) -> Option<(Weak<RemoteConnection>, Arc<()>)> {
        self.connection
            .as_ref()
            .zip(self.writer_process.as_ref())
            .map(|(connection, process)| (connection.clone(), process.clone()))
    }

    pub(crate) fn set_admitted_foreign_proof(&mut self, proof: Option<bool>) {
        self.admitted_foreign_proof = proof;
    }

    /// Retains the observing frame's live connection, admitted foreign-peer
    /// proof, and SSH child identity while discarding probed path entries when
    /// cached proxy metadata came from a different child process.
    pub(crate) fn with_unknown_paths(&self) -> Self {
        Self {
            paths: HashMap::new(),
            writer_process: self.writer_process.clone(),
            connection: self.connection.clone(),
            admitted_foreign_proof: self.admitted_foreign_proof,
            unknown_paths: true,
        }
    }

    fn apply_admitted_proof(&self, resolution: EngramWriterWorkdir) -> Option<EngramWriterWorkdir> {
        match (&resolution, self.admitted_foreign_proof) {
            (
                EngramWriterWorkdir::ProxyOutsideWorktrees(_)
                | EngramWriterWorkdir::UnknownProxyScope(_),
                Some(true),
            ) => None,
            (EngramWriterWorkdir::ProxyOutsideWorktrees(_), Some(false)) => {
                Some(EngramWriterWorkdir::ProxyOutsideWorktrees(None))
            }
            (EngramWriterWorkdir::UnknownProxyScope(_), Some(false)) => {
                Some(EngramWriterWorkdir::UnknownProxyScope(None))
            }
            _ => Some(resolution),
        }
    }

    /// Resolves a workdir for marking using the single atomic admission proof
    /// when present. Returns `None` when the admission proved a direct foreign
    /// SSH peer and the workdir is genuinely unknown or probed outside local
    /// worktrees (C3a/C5). A concrete workdir without a probe result resolves
    /// to `InconclusiveProxy` so unfinished or skipped probes never exempt a
    /// known path.
    pub(super) fn resolve_for_marking(&self, workdir: Option<&str>) -> Option<EngramWriterWorkdir> {
        let resolution = match workdir {
            None => EngramWriterWorkdir::UnknownProxyScope(self.transport()),
            Some(_) if self.unknown_paths => {
                EngramWriterWorkdir::UnknownProxyScope(self.transport())
            }
            Some(path) => self
                .paths
                .get(path)
                .cloned()
                .unwrap_or(EngramWriterWorkdir::InconclusiveProxy),
        };
        self.apply_admitted_proof(resolution)
    }

    /// Like `resolve_for_marking`, but preserves `record`'s cached
    /// same-process/same-workdir resolution when no fresh probe exists, and
    /// retains an already-established local `Worktree` resolution rather than
    /// downgrading it to `InconclusiveProxy` on an unfinished fresh probe.
    pub(super) fn resolve_for_record_marking(
        &self,
        record: &SessionRecord,
        workdir: &str,
    ) -> Option<EngramWriterWorkdir> {
        let same_process = same_writer_process(
            record.engram.remote_writer_process.as_ref(),
            self.writer_process.as_ref(),
        );
        let cached = record
            .engram
            .workdir_worktree
            .as_ref()
            .filter(|(cached, _)| same_process && cached == workdir)
            .map(|(_, resolution)| resolution.clone());
        let resolution = match (self.paths.get(workdir), cached) {
            (
                Some(EngramWriterWorkdir::InconclusiveProxy),
                Some(EngramWriterWorkdir::Worktree(key)),
            ) => EngramWriterWorkdir::Worktree(key),
            (Some(fresh), _) => fresh.clone(),
            (None, Some(existing)) => existing,
            (None, None) if self.unknown_paths => {
                EngramWriterWorkdir::UnknownProxyScope(self.transport())
            }
            (None, None) => EngramWriterWorkdir::InconclusiveProxy,
        };
        self.apply_admitted_proof(resolution)
    }
}

pub(crate) fn same_writer_process(a: Option<&Arc<()>>, b: Option<&Arc<()>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

pub(crate) fn note_engram_remote_writer_process(
    record: &mut SessionRecord,
    observed: Option<&Arc<()>>,
) {
    record.engram.remote_writer_process = observed.cloned();
    record.engram.workdir_worktree = None;
}

/// Preserves or attaches the child-bound cached workdir resolution for an
/// admitted observation from `workdirs`, falling back to
/// `UnknownProxyScope(transport)` only when `workdirs.unknown_paths` marks the
/// path scope as genuinely unknown, while leaving an unprobed concrete workdir
/// unresolved (`None`) and retaining an explicit local `Worktree` resolution.
pub(crate) fn note_engram_remote_writer_resolution(
    record: &mut SessionRecord,
    observed: Option<&Arc<()>>,
    workdirs: &EngramRemoteWriterWorkdirs,
) {
    let same_process = same_writer_process(record.engram.remote_writer_process.as_ref(), observed);
    let existing = record
        .engram
        .workdir_worktree
        .as_ref()
        .filter(|(workdir, _)| same_process && workdir == &record.session.workdir)
        .map(|(_, resolution)| resolution.clone());
    record.engram.remote_writer_process = observed.cloned();
    let resolution = match (workdirs.paths.get(&record.session.workdir), existing) {
        (
            Some(EngramWriterWorkdir::InconclusiveProxy),
            Some(EngramWriterWorkdir::Worktree(key)),
        ) => Some(EngramWriterWorkdir::Worktree(key)),
        (Some(fresh), _) => Some(fresh.clone()),
        (None, Some(existing)) => Some(existing),
        (None, None) if workdirs.unknown_paths => workdirs
            .transport()
            .map(|transport| EngramWriterWorkdir::UnknownProxyScope(Some(transport))),
        (None, None) => None,
    };
    record.engram.workdir_worktree =
        resolution.map(|resolution| (record.session.workdir.clone(), resolution));
}

/// A status-only frame cannot attest to a workdir last supplied by another child.
/// When it arrives from the same child while the path has not been probed yet
/// (or only holds an `UnknownProxyScope` placeholder), attach `workdirs`'s
/// probed resolution without overwriting an already cached local-worktree or
/// inconclusive lookup.
pub(crate) fn note_engram_remote_writer_status(
    record: &mut SessionRecord,
    observed: Option<&Arc<()>>,
    workdirs: &EngramRemoteWriterWorkdirs,
) {
    if !same_writer_process(record.engram.remote_writer_process.as_ref(), observed) {
        note_engram_remote_writer_process(record, None);
    } else if record
        .engram
        .workdir_worktree
        .as_ref()
        .is_none_or(|(workdir, existing)| {
            workdir != &record.session.workdir
                || matches!(existing, EngramWriterWorkdir::UnknownProxyScope(_))
        })
    {
        note_engram_remote_writer_resolution(record, observed, workdirs);
    }
}

/// Called under the authority guard when observing or applying a remote write.
/// An off-lock result is only usable for the workdir being evaluated.
pub(crate) fn mark_engram_remote_writer(
    inner: &mut StateInner,
    index: usize,
    workdirs: &EngramRemoteWriterWorkdirs,
    act: EngramWriterAct<'_>,
) {
    let workdir = inner.sessions[index].session.workdir.clone();
    mark_engram_remote_writer_for_workdir(inner, index, &workdir, workdirs, act);
}

pub(crate) fn mark_engram_remote_writer_for_workdir(
    inner: &mut StateInner,
    index: usize,
    workdir: &str,
    workdirs: &EngramRemoteWriterWorkdirs,
    act: EngramWriterAct<'_>,
) {
    let Some(resolution) = workdirs.resolve_for_record_marking(&inner.sessions[index], workdir)
    else {
        return;
    };
    let record = &mut inner.sessions[index];
    let previous = record
        .engram
        .workdir_worktree
        .replace((record.session.workdir.clone(), resolution));
    engram_mark_checks_overlapped_by(inner, index, act);
    inner.sessions[index].engram.workdir_worktree = previous;
}

/// Marks open checks for a known proxy whose workdir at the time of the act
/// cannot be narrowed to its current workdir (for example, a late frame older
/// than a workdir move). Carries the observed connection so a proven direct
/// foreign peer still marks nothing.
pub(crate) fn mark_engram_remote_writer_unknown_scope(
    inner: &mut StateInner,
    index: usize,
    workdirs: &EngramRemoteWriterWorkdirs,
    act: EngramWriterAct<'_>,
) {
    let Some(resolution) = workdirs.resolve_for_marking(None) else {
        return;
    };
    let record = &mut inner.sessions[index];
    let previous = record
        .engram
        .workdir_worktree
        .replace((record.session.workdir.clone(), resolution));
    engram_mark_checks_overlapped_by(inner, index, act);
    inner.sessions[index].engram.workdir_worktree = previous;
}

/// Marks open checks for a write-bearing observation from a remote session
/// that has no local proxy record yet. Uses the probed `workdir` when the
/// observation carried one; when the workdir is unknown or outside local
/// worktrees, marks every worktree unless the connection is proven a single
/// direct connection to a non-local address.
pub(crate) fn mark_engram_untracked_remote_writer(
    inner: &mut StateInner,
    remote_id: &str,
    remote_session_id: &str,
    workdir: Option<&str>,
    workdirs: &EngramRemoteWriterWorkdirs,
    act: EngramWriterAct<'_>,
) {
    let (active_check_sessions, carried_check_sessions) = {
        let session_index = inner.engram_hazard_index.refresh_sessions(&inner.sessions);
        let active: Vec<usize> = session_index
            .active_turn_check_sessions
            .iter()
            .copied()
            .collect();
        let carried: Vec<usize> = if matches!(act, EngramWriterAct::Presence) {
            Vec::new()
        } else {
            session_index
                .carried_check_sessions
                .iter()
                .copied()
                .filter(|&other| {
                    inner.sessions[other]
                        .engram
                        .carried_checks
                        .iter()
                        .any(|check| check.fence.is_none() && !check.ended())
                })
                .collect()
        };
        (active, carried)
    };
    if active_check_sessions.is_empty() && carried_check_sessions.is_empty() {
        return;
    }
    let Some(resolved) = workdirs.resolve_for_marking(workdir) else {
        return;
    };
    let (writer_worktrees, active_reason_detail) = match resolved {
        EngramWriterWorkdir::Worktree(key) => (
            vec![Some(key.clone())],
            format!("works in this worktree (its resolved key {key})"),
        ),
        EngramWriterWorkdir::ProxyOutsideWorktrees(conn) => {
            if engram_remote_connection_proves_elsewhere(
                &inner.preferences.remotes,
                remote_id,
                conn.as_ref(),
            ) {
                return;
            }
            (
                vec![None],
                "has an UNRESOLVED workdir: it lies in no worktree here and no live \
                 direct SSH peer is proven outside this host, so it counts in every worktree"
                    .to_owned(),
            )
        }
        EngramWriterWorkdir::UnknownProxyScope(conn) => {
            if engram_remote_connection_proves_elsewhere(
                &inner.preferences.remotes,
                remote_id,
                conn.as_ref(),
            ) {
                return;
            }
            let detail = if workdir.is_some() {
                "has an UNRESOLVED workdir: its workdir scope at that act is unknown and no \
                 live direct SSH peer is proven outside this host, so it counts in every \
                 worktree"
            } else {
                "has an UNRESOLVED workdir (no local proxy record yet) and no live direct SSH \
                 peer is proven outside this host, so it counts in every worktree"
            };
            (vec![None], detail.to_owned())
        }
        EngramWriterWorkdir::InconclusiveProxy => (
            vec![None],
            "has an UNRESOLVED workdir: local path lookup was inconclusive, so it counts \
             in every worktree"
                .to_owned(),
        ),
    };
    let active_who =
        format!("remote session {remote_session_id}, a remote proxy of remote {remote_id},");
    if !active_check_sessions.is_empty() {
        let active_reason = format!("{active_who} {active_reason_detail}");
        let mut reasons = Vec::new();
        for &other in &active_check_sessions {
            for check in &inner.sessions[other].engram.active_turn_checks {
                let root = engram_path_key(&check.target.root);
                if check.open_to_writes()
                    && engram_worktrees_may_hold(&writer_worktrees, &root)
                    && !reasons.iter().any(|(known, _)| *known == root)
                {
                    reasons.push((root, active_reason.clone()));
                }
            }
        }
        engram_apply_active_overlap_reasons(
            inner,
            &active_check_sessions,
            &writer_worktrees,
            None,
            &reasons,
            act.describe(),
        );
    }
    if !carried_check_sessions.is_empty() {
        let carried_who = format!("remote session {remote_session_id} (remote {remote_id})");
        if let Some(plan) =
            engram_build_carried_fence_plan_for_who(&carried_who, &writer_worktrees, act)
        {
            engram_apply_carried_fence_plan(inner, &carried_check_sessions, None, &plan);
        }
    }
}

/// Pre-apply capture of a remote proxy's overlap/fence scope for broad
/// snapshots that remove a proxy, so rolled-back snapshots never mutate local
/// checks while admitted snapshots still apply the removed proxy's last scope.
pub(crate) struct EngramDeferredRemoteWriterMark {
    writer_session_id: String,
    active_worktrees: Vec<Option<String>>,
    active_reasons: Vec<(String, String)>,
    did: &'static str,
    carried: Option<EngramCarriedFencePlan>,
}

pub(crate) fn capture_engram_remote_writer_mark(
    inner: &mut StateInner,
    index: usize,
    workdirs: &EngramRemoteWriterWorkdirs,
    act: EngramWriterAct<'_>,
) -> Option<EngramDeferredRemoteWriterMark> {
    if matches!(act, EngramWriterAct::Presence)
        && inner.sessions[index].named_root_continuation_pending_provider()
    {
        return None;
    }
    let (other_active_check_sessions, has_other_carried) = {
        let session_index = inner.engram_hazard_index.refresh_sessions(&inner.sessions);
        let active: Vec<usize> = session_index
            .active_turn_check_sessions
            .iter()
            .copied()
            .filter(|&other| other != index)
            .collect();
        let carried = !matches!(act, EngramWriterAct::Presence)
            && session_index.carried_check_sessions.iter().any(|&other| {
                other != index
                    && inner.sessions[other]
                        .engram
                        .carried_checks
                        .iter()
                        .any(|check| check.fence.is_none() && !check.ended())
            });
        (active, carried)
    };
    if other_active_check_sessions.is_empty() && !has_other_carried {
        return None;
    }
    if !engram_session_may_write_cached(inner, index) {
        return None;
    }
    let Some(resolution) = workdirs.resolve_for_record_marking(
        &inner.sessions[index],
        &inner.sessions[index].session.workdir,
    ) else {
        return None;
    };
    let record = &mut inner.sessions[index];
    let previous = record
        .engram
        .workdir_worktree
        .replace((record.session.workdir.clone(), resolution));

    let active_worktrees = engram_writer_worktrees(inner, index);
    let active_reasons = engram_collect_active_overlap_reasons(
        inner,
        index,
        &other_active_check_sessions,
        &active_worktrees,
    );

    let record = &inner.sessions[index];
    let writer_session_id = record.session.id.clone();
    let carried = if has_other_carried {
        engram_build_carried_fence_plan(record, &active_worktrees, act)
    } else {
        None
    };

    inner.sessions[index].engram.workdir_worktree = previous;

    if active_reasons.is_empty() && carried.is_none() {
        return None;
    }
    Some(EngramDeferredRemoteWriterMark {
        writer_session_id,
        active_worktrees,
        active_reasons,
        did: act.describe(),
        carried,
    })
}

impl EngramDeferredRemoteWriterMark {
    pub(crate) fn apply(self, inner: &mut StateInner) {
        let (other_active_check_sessions, other_carried_check_sessions) = {
            let session_index = inner.engram_hazard_index.refresh_sessions(&inner.sessions);
            let active: Vec<usize> = session_index
                .active_turn_check_sessions
                .iter()
                .copied()
                .filter(|&other| inner.sessions[other].session.id != self.writer_session_id)
                .collect();
            let carried: Vec<usize> = if self.carried.is_some() {
                session_index
                    .carried_check_sessions
                    .iter()
                    .copied()
                    .filter(|&other| inner.sessions[other].session.id != self.writer_session_id)
                    .collect()
            } else {
                Vec::new()
            };
            (active, carried)
        };
        engram_apply_active_overlap_reasons(
            inner,
            &other_active_check_sessions,
            &self.active_worktrees,
            None,
            &self.active_reasons,
            self.did,
        );
        if let Some(plan) = self.carried {
            engram_apply_carried_fence_plan(inner, &other_carried_check_sessions, None, &plan);
        }
    }
}

impl AppState {
    pub(crate) fn resolve_engram_remote_writer_workdirs(
        &self,
        remote_id: &str,
        workdirs: impl IntoIterator<Item = String>,
        writer_process: Option<&Arc<()>>,
    ) -> EngramRemoteWriterWorkdirs {
        self.resolve_engram_remote_writer_workdirs_with(
            remote_id,
            workdirs,
            writer_process,
            probe_proxy_worktrees,
        )
    }

    pub(crate) fn resolve_engram_remote_writer_workdirs_with(
        &self,
        remote_id: &str,
        workdirs: impl IntoIterator<Item = String>,
        writer_process: Option<&Arc<()>>,
        probe: impl FnOnce(HashSet<String>) -> HashMap<String, ProxyWorktree>,
    ) -> EngramRemoteWriterWorkdirs {
        let connection = writer_process
            .and_then(|_| engram_remote_writer_connection(&self.remote_registry, remote_id));
        if let Some(connection) = connection.as_ref() {
            connection.settle_writer_peer_if_pending();
        }
        let requested: HashSet<String> = workdirs.into_iter().collect();
        let probed = probe(requested.clone());
        let paths = requested
            .into_iter()
            .map(|path| {
                let resolution = resolve_engram_remote_writer_workdir(
                    probed.get(&path),
                    connection.as_ref(),
                    writer_process,
                );
                (path, resolution)
            })
            .collect();
        EngramRemoteWriterWorkdirs {
            paths,
            writer_process: writer_process.cloned(),
            connection: connection.as_ref().map(Arc::downgrade),
            admitted_foreign_proof: None,
            unknown_paths: false,
        }
    }
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy)]
struct TcpConnection {
    pid: u32,
    local: SocketAddr,
    remote: SocketAddr,
    listening: bool,
}

#[cfg(any(windows, target_os = "linux", test))]
fn normalized_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(ip) => ip.to_ipv4_mapped().map_or(IpAddr::V6(ip), IpAddr::V4),
        ip => ip,
    }
}

#[cfg(any(windows, test))]
fn connections_prove_ipv4_loopback_listener(
    connections: &[TcpConnection],
    pid: u32,
    port: u16,
) -> bool {
    if port == 0 {
        return false;
    }
    let mut owned = false;
    let mut other = false;
    for socket in connections {
        if !socket.listening || socket.local.port() != port {
            continue;
        }
        if matches!(
            normalized_ip(socket.local.ip()),
            IpAddr::V4(ip) if ip == Ipv4Addr::LOCALHOST || ip == Ipv4Addr::UNSPECIFIED
        ) {
            if socket.pid == pid {
                owned = true;
            } else {
                other = true;
            }
        }
    }
    owned && !other
}

#[cfg(any(target_os = "linux", test))]
fn parse_linux_proc_net_local(local_address: &str) -> Option<(IpAddr, u16)> {
    let (hex_ip, hex_port) = local_address.split_once(':')?;
    let port = u16::from_str_radix(hex_port, 16).ok()?;
    let ip = match hex_ip.len() {
        8 => IpAddr::V4(Ipv4Addr::from(
            u32::from_str_radix(hex_ip, 16).ok()?.to_ne_bytes(),
        )),
        32 => {
            let mut bytes = [0u8; 16];
            for (index, chunk) in hex_ip.as_bytes().chunks_exact(8).enumerate() {
                let word = std::str::from_utf8(chunk).ok()?;
                let raw = u32::from_str_radix(word, 16).ok()?.to_ne_bytes();
                bytes[index * 4..(index + 1) * 4].copy_from_slice(&raw);
            }
            normalized_ip(IpAddr::V6(Ipv6Addr::from(bytes)))
        }
        _ => return None,
    };
    Some((ip, port))
}

#[cfg(any(target_os = "linux", test))]
fn linux_proc_net_tcp_lines_prove_ipv4_loopback_listener(
    tcp_v4: &str,
    tcp_v6: Option<&str>,
    owned_inodes: &HashSet<u64>,
    port: u16,
) -> bool {
    if port == 0 || owned_inodes.is_empty() {
        return false;
    }
    let mut owned = false;
    let mut other = false;
    for line in tcp_v4
        .lines()
        .skip(1)
        .chain(tcp_v6.into_iter().flat_map(|text| text.lines().skip(1)))
    {
        let mut fields = line.split_whitespace();
        let _slot = fields.next();
        let Some(local_address) = fields.next() else {
            continue;
        };
        let _remote_address = fields.next();
        let Some(state) = fields.next() else {
            continue;
        };
        if state != "0A" {
            continue;
        }
        let Some(inode_raw) = fields.nth(5) else {
            continue;
        };
        let Ok(inode) = inode_raw.parse::<u64>() else {
            continue;
        };
        let Some((ip, local_port)) = parse_linux_proc_net_local(local_address) else {
            continue;
        };
        if local_port != port {
            continue;
        }
        if matches!(
            ip,
            IpAddr::V4(v4) if v4 == Ipv4Addr::LOCALHOST || v4 == Ipv4Addr::UNSPECIFIED
        ) {
            if owned_inodes.contains(&inode) {
                owned = true;
            } else {
                other = true;
            }
        }
    }
    owned && !other
}

#[cfg(target_os = "linux")]
fn linux_process_socket_inodes(pid: u32) -> Option<HashSet<u64>> {
    let entries = fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
    let mut inodes = HashSet::new();
    for entry in entries.flatten() {
        if let Ok(target) = fs::read_link(entry.path())
            && let Some(raw) = target.to_str()
            && let Some(rest) = raw.strip_prefix("socket:[")
            && let Some(num) = rest.strip_suffix(']')
            && let Ok(inode) = num.parse::<u64>()
        {
            inodes.insert(inode);
        }
    }
    Some(inodes)
}

/// Positively verifies via the OS socket-owner table that `pid` (and no other
/// process) owns the IPv4 TCP listener that `http://127.0.0.1:<port>` connects
/// to. Fails closed when the table is unavailable or another process listens on
/// that port.
pub(crate) fn process_owns_ipv4_loopback_listener(pid: u32, port: u16) -> bool {
    if port == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        tcp_connections().is_some_and(|connections| {
            connections_prove_ipv4_loopback_listener(&connections, pid, port)
        })
    }
    #[cfg(target_os = "linux")]
    {
        let Some(owned_inodes) = linux_process_socket_inodes(pid) else {
            return false;
        };
        let Ok(tcp_v4) = fs::read_to_string("/proc/net/tcp") else {
            return false;
        };
        let tcp_v6 = fs::read_to_string("/proc/net/tcp6").ok();
        linux_proc_net_tcp_lines_prove_ipv4_loopback_listener(
            &tcp_v4,
            tcp_v6.as_deref(),
            &owned_inodes,
            port,
        )
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let output = match std::process::Command::new("lsof")
            .args(["-nP", "-F", "pn", &format!("-iTCP:{port}"), "-sTCP:LISTEN"])
            .output()
        {
            Ok(output) if output.status.success() => output,
            _ => return false,
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        let loopback = format!("127.0.0.1:{port}");
        let wildcard = format!("*:{port}");
        let mut current_pid: Option<u32> = None;
        let mut owned = false;
        let mut other = false;
        for line in stdout.lines() {
            if let Some(rest) = line.strip_prefix('p') {
                current_pid = rest.parse::<u32>().ok();
            } else if let Some(name) = line.strip_prefix('n')
                && (name == loopback || name == wildcard)
            {
                if current_pid == Some(pid) {
                    owned = true;
                } else {
                    other = true;
                }
            }
        }
        owned && !other
    }
}

#[cfg(any(windows, test))]
fn direct_foreign_peer(
    connections: &[TcpConnection],
    pid: u32,
    forward_port: u16,
    ssh_port: u16,
    direct_peer: Option<SocketAddr>,
    address_may_be_local: impl FnOnce(SocketAddr) -> bool,
) -> bool {
    let Some(direct_peer) = direct_peer else {
        return false;
    };
    let mut outbound = connections.iter().filter(|socket| {
        socket.pid == pid
            && !socket.listening
            && !(socket.local.port() == forward_port
                && normalized_ip(socket.local.ip()).is_loopback()
                && normalized_ip(socket.remote.ip()).is_loopback())
    });
    let Some(socket) = outbound.next() else {
        return false;
    };
    let ip = normalized_ip(socket.remote.ip());
    outbound.next().is_none()
        // An established row has no direction. A local port used by the
        // child to accept connections cannot identify its outbound peer.
        && socket.local.port() != forward_port
        && !connections.iter().any(|listener| {
            listener.pid == pid
                && listener.listening
                && listener.local.port() == socket.local.port()
        })
        && socket.remote.port() == ssh_port
        && direct_peer.port() == ssh_port
        && normalized_ip(direct_peer.ip()) == ip
        && !ip.is_loopback()
        && !ip.is_unspecified()
        && ip != normalized_ip(socket.local.ip())
        // Scope IDs are unnecessary for a positive proof. A scoped peer or
        // link-local address stays conservative even if a bind would fail.
        && !matches!(socket.remote, SocketAddr::V6(address)
            if address.scope_id() != 0 || address.ip().is_unicast_link_local())
        && !address_may_be_local(socket.remote)
}

#[cfg(windows)]
fn address_may_be_local(peer: SocketAddr) -> bool {
    let address = SocketAddr::new(normalized_ip(peer.ip()), 0);
    bind_may_be_local(std::net::UdpSocket::bind(address).map(drop))
}

#[cfg(any(windows, test))]
fn bind_may_be_local(result: std::io::Result<()>) -> bool {
    // Only an address unavailable on this host is affirmative evidence.
    !matches!(result, Err(error) if error.kind() == std::io::ErrorKind::AddrNotAvailable)
}

#[cfg(windows)]
fn tcp_v6_address(bytes: [u8; 16], port: u32, scope: u32) -> SocketAddr {
    SocketAddr::V6(std::net::SocketAddrV6::new(
        bytes.into(),
        u16::from_be(port as u16),
        0,
        u32::from_be(scope),
    ))
}

#[cfg(windows)]
fn tcp_connections() -> Option<Vec<TcpConnection>> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        MIB_TCP_STATE_ESTAB, MIB_TCP_STATE_LISTEN, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID,
    };

    const AF_INET: u32 = 2;
    const AF_INET6: u32 = 23;
    let port = |raw: u32| u16::from_be(raw as u16);
    let v4 = tcp_table::<MIB_TCPROW_OWNER_PID>(AF_INET)?;
    let v6 = tcp_table::<MIB_TCP6ROW_OWNER_PID>(AF_INET6)?;
    let mut connections = Vec::new();
    for row in v4 {
        let listening = row.dwState == MIB_TCP_STATE_LISTEN as u32;
        if listening || row.dwState == MIB_TCP_STATE_ESTAB as u32 {
            connections.push(TcpConnection {
                pid: row.dwOwningPid,
                local: SocketAddr::from((row.dwLocalAddr.to_ne_bytes(), port(row.dwLocalPort))),
                remote: SocketAddr::from((row.dwRemoteAddr.to_ne_bytes(), port(row.dwRemotePort))),
                listening,
            });
        }
    }
    for row in v6 {
        let listening = row.dwState == MIB_TCP_STATE_LISTEN as u32;
        if listening || row.dwState == MIB_TCP_STATE_ESTAB as u32 {
            connections.push(TcpConnection {
                pid: row.dwOwningPid,
                local: tcp_v6_address(row.ucLocalAddr, row.dwLocalPort, row.dwLocalScopeId),
                remote: tcp_v6_address(row.ucRemoteAddr, row.dwRemotePort, row.dwRemoteScopeId),
                listening,
            });
        }
    }
    Some(connections)
}

// The native table is a count followed by aligned rows of the requested
// family. Retry when connections appear between the sizing and read calls.
#[cfg(windows)]
fn tcp_table<Row: Copy>(family: u32) -> Option<Vec<Row>> {
    use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, TCP_TABLE_OWNER_PID_ALL,
    };

    let mut size = 0u32;
    for _ in 0..4 {
        let words = (size as usize).div_ceil(8) + 1;
        let mut buffer = vec![0u64; words];
        let mut available = u32::try_from(words * 8).ok()?;
        // SAFETY: buffer is aligned and writable for the input byte count.
        let result = unsafe {
            GetExtendedTcpTable(
                buffer.as_mut_ptr().cast(),
                &mut available,
                0,
                family,
                TCP_TABLE_OWNER_PID_ALL,
                0,
            )
        };
        if result == ERROR_INSUFFICIENT_BUFFER {
            size = available;
            continue;
        }
        let available = available as usize;
        if result != NO_ERROR || !(4..=words * 8).contains(&available) {
            return None;
        }
        let bytes = buffer.as_ptr().cast::<u8>();
        // SAFETY: a successful call supplies the initialized count.
        let count = unsafe { bytes.cast::<u32>().read() } as usize;
        let offset = std::mem::size_of::<u32>().next_multiple_of(std::mem::align_of::<Row>());
        let end = offset.checked_add(count.checked_mul(std::mem::size_of::<Row>())?)?;
        if end > available {
            return None;
        }
        // SAFETY: callers supply the native integer-only row type for the
        // family, and every row is aligned and within the returned table.
        let rows = unsafe { std::slice::from_raw_parts(bytes.add(offset).cast::<Row>(), count) };
        return Some(rows.to_vec());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::TEST_PHASE_DEADLOCK_GUARD;

    #[test]
    fn a_stuck_proxy_path_probe_does_not_hold_its_caller() {
        let active_probes = Arc::new(AtomicUsize::new(0));
        let (entered, observed) = mpsc::channel();
        let (expire, expired) = mpsc::channel::<()>();
        let (release, blocked) = mpsc::channel::<()>();
        let (done, results) = mpsc::channel();
        let caller_slots = active_probes.clone();
        let caller = std::thread::spawn(move || {
            let result = probe_proxy_worktrees_with_deadline(
                HashSet::from(["slow-path".to_owned()]),
                caller_slots,
                move |_receiver| {
                    expired
                        .recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
                        .expect("deadline expiry delivered");
                    None
                },
                || false,
                move |_| {
                    entered.send(()).unwrap();
                    let _ = blocked.recv();
                    ProxyWorktree::Outside
                },
            );
            done.send(result).unwrap();
        });
        observed
            .recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
            .expect("probe entered");
        expire.send(()).unwrap();
        let result = results.recv_timeout(TEST_PHASE_DEADLOCK_GUARD);
        assert_eq!(active_probes.load(Ordering::Relaxed), 1);
        // A saturated slot pool fails closed immediately without spawning.
        let full_slots = Arc::new(AtomicUsize::new(MAX_PROXY_PATH_PROBES));
        let saturated = probe_proxy_worktrees_with_deadline(
            HashSet::from(["skipped-path".to_owned()]),
            full_slots,
            |_| panic!("saturated probe pool must not spawn or wait"),
            || false,
            |_| panic!("saturated probe pool must not run lookup"),
        );
        assert!(saturated.is_empty());
        drop(release);
        caller.join().unwrap();
        assert!(
            result
                .expect("caller returned while the probe was held")
                .is_empty()
        );
    }

    #[test]
    fn windows_mounted_posix_paths_stay_inconclusive() {
        for path in [
            "/mnt/c/github/Personal/TermAl",
            "/mnt/C",
            "/cygdrive/d/work",
            "/c/github/Personal/TermAl",
            "/c",
        ] {
            assert!(
                is_windows_mounted_posix_path(path),
                "expected Windows-mounted POSIX path to stay inconclusive: {path}"
            );
        }
        for path in [
            "/home/greg/github/TermAl",
            "/Users/greg/github/TermAl",
            "/tmp/repo",
            "/mnt/storage/repo",
            "relative/path",
        ] {
            assert!(
                !is_windows_mounted_posix_path(path),
                "expected foreign POSIX path to remain outside: {path}"
            );
        }
    }

    #[test]
    fn ssh_startup_log_buffer_tracks_pending_direct_disqualified_and_bounded_tail() {
        let mut buf = SshStartupLogBuffer::new();
        buf.push(b"debug1: Connecting to target.example [192.0.2.20] port 2222.\r\n");
        assert_eq!(buf.direct_peer_status(), SshStartupPeerStatus::Pending);
        buf.push(b"debug1: Connection established.\r\n");
        assert_eq!(
            buf.direct_peer_status(),
            SshStartupPeerStatus::Direct("192.0.2.20:2222".parse().unwrap())
        );

        let mut proxied = SshStartupLogBuffer::new();
        proxied.push(b"debug1: Executing proxy command: exec nc target 22\r\n");
        assert_eq!(
            proxied.direct_peer_status(),
            SshStartupPeerStatus::Disqualified
        );

        // Even after >32 KiB of debug output overflows the startup prefix, the
        // bounded tail preserves the real error line for failure diagnostics.
        let mut noisy = SshStartupLogBuffer::new();
        noisy.push(b"warning: earlier startup warning\n");
        let filler = vec![b'd'; SshStartupLogBuffer::PREFIX_LIMIT + 1024];
        noisy.push(b"debug1: ");
        noisy.push(&filler);
        noisy.push(b"\nssh: connect to host target port 22: Connection refused\n");
        noisy.push(b"Authenticated to target ([192.0.2.20]:22) using \"publickey\".\n");
        noisy.push(b"Transferred: sent 1200, received 800 bytes, in 0.1 seconds\n");
        noisy.push(b"Bytes per second: sent 12000.0, received 8000.0\n");
        assert_eq!(
            noisy.direct_peer_status(),
            SshStartupPeerStatus::Disqualified
        );
        assert_eq!(
            noisy.failure_suffix(),
            ": ssh: connect to host target port 22: Connection refused"
        );
    }

    fn connection(pid: u32, local: &str, remote: &str) -> TcpConnection {
        TcpConnection {
            pid,
            local: local.parse().unwrap(),
            remote: remote.parse().unwrap(),
            listening: false,
        }
    }

    #[test]
    fn only_one_foreign_ssh_socket_of_the_admitted_pid_proves_elsewhere() {
        let direct = connection(7, "192.0.2.10:50000", "192.0.2.20:2222");
        let forward = connection(7, "[::ffff:127.0.0.1]:8877", "[::1]:50123");
        let other_process = connection(8, "192.0.2.10:50001", "192.0.2.20:2222");
        let extra_socket = connection(7, "192.0.2.10:50002", "192.0.2.30:2222");
        let loopback = connection(7, "[::1]:50000", "[::ffff:127.0.0.1]:2222");
        let other_port = connection(7, "192.0.2.10:50000", "192.0.2.20:8080");

        assert!(direct_foreign_peer(
            &[direct, forward, other_process],
            7,
            8877,
            2222,
            Some(direct.remote),
            |_| false
        ));
        for sockets in [
            vec![forward, other_process],
            vec![direct, extra_socket],
            vec![loopback],
            vec![other_port],
        ] {
            assert!(!direct_foreign_peer(
                &sockets,
                7,
                8877,
                2222,
                Some(direct.remote),
                |_| false
            ));
        }
        assert!(!direct_foreign_peer(
            &[direct],
            7,
            8877,
            2222,
            Some(direct.remote),
            |_| true
        ));
    }

    #[test]
    fn accepted_forwards_do_not_prove_an_outbound_peer() {
        let own_forward = connection(7, "192.0.2.10:8877", "192.0.2.20:2222");
        let configured_forward = connection(7, "192.0.2.10:8878", "192.0.2.20:2222");
        let listener = TcpConnection {
            listening: true,
            ..connection(7, "[::]:8878", "[::]:0")
        };
        for sockets in [vec![own_forward], vec![configured_forward, listener]] {
            let peer = sockets[0].remote;
            assert!(!direct_foreign_peer(
                &sockets,
                7,
                8877,
                2222,
                Some(peer),
                |_| { panic!("an accepted socket cannot reach the bind proof") }
            ));
        }
    }

    #[test]
    fn only_an_address_not_available_locally_is_affirmative_foreign_evidence() {
        use std::io::ErrorKind;
        assert!(bind_may_be_local(Ok(())));
        assert!(bind_may_be_local(Err(ErrorKind::PermissionDenied.into())));
        assert!(!bind_may_be_local(Err(ErrorKind::AddrNotAvailable.into())));
    }

    #[test]
    fn ipv4_loopback_listener_ownership_requires_exclusive_listening_socket_of_child_pid() {
        let listen_loopback = TcpConnection {
            listening: true,
            ..connection(42, "127.0.0.1:43123", "0.0.0.0:0")
        };
        let listen_mapped = TcpConnection {
            listening: true,
            ..connection(42, "[::ffff:127.0.0.1]:43123", "[::]:0")
        };
        let listen_v6_only = TcpConnection {
            listening: true,
            ..connection(42, "[::1]:43123", "[::]:0")
        };
        let established_loopback = connection(42, "127.0.0.1:43123", "127.0.0.1:54321");
        let other_listener = TcpConnection {
            listening: true,
            ..connection(99, "127.0.0.1:43123", "0.0.0.0:0")
        };
        let other_wildcard = TcpConnection {
            listening: true,
            ..connection(99, "0.0.0.0:43123", "0.0.0.0:0")
        };

        assert!(connections_prove_ipv4_loopback_listener(
            &[listen_loopback],
            42,
            43123
        ));
        assert!(connections_prove_ipv4_loopback_listener(
            &[listen_mapped],
            42,
            43123
        ));
        assert!(!connections_prove_ipv4_loopback_listener(
            &[listen_loopback],
            42,
            0
        ));
        assert!(!connections_prove_ipv4_loopback_listener(
            &[listen_v6_only],
            42,
            43123
        ));
        assert!(!connections_prove_ipv4_loopback_listener(
            &[established_loopback],
            42,
            43123
        ));
        assert!(!connections_prove_ipv4_loopback_listener(
            &[other_listener],
            42,
            43123
        ));
        assert!(!connections_prove_ipv4_loopback_listener(
            &[listen_loopback, other_listener],
            42,
            43123
        ));
        assert!(!connections_prove_ipv4_loopback_listener(
            &[listen_loopback, other_wildcard],
            42,
            43123
        ));
    }

    #[test]
    fn linux_proc_net_tcp_parser_proves_exclusive_ipv4_loopback_listener() {
        let port = 43123u16;
        let hex_port = format!("{port:04X}");
        let hex_loopback = format!("{:08X}", u32::from_ne_bytes([127, 0, 0, 1]));
        let tcp_v4 = format!(
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
               0: {hex_loopback}:{hex_port} 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 77777 1 00000000 100 0 0 10 0\n"
        );
        let owned = HashSet::from([77777u64]);
        let different = HashSet::from([88888u64]);
        assert!(linux_proc_net_tcp_lines_prove_ipv4_loopback_listener(
            &tcp_v4, None, &owned, port
        ));
        assert!(!linux_proc_net_tcp_lines_prove_ipv4_loopback_listener(
            &tcp_v4, None, &different, port
        ));

        // Another listener on the same port (e.g. IPv4-mapped in tcp6) fails closed.
        let w2 = format!("{:08X}", u32::from_ne_bytes([0, 0, 0xFF, 0xFF]));
        let tcp_v6_conflict = format!(
            "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
               0: 0000000000000000{w2}{hex_loopback}:{hex_port} 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 99999 1 00000000 100 0 0 10 0\n"
        );
        assert!(!linux_proc_net_tcp_lines_prove_ipv4_loopback_listener(
            &tcp_v4,
            Some(&tcp_v6_conflict),
            &owned,
            port
        ));
        // Owned IPv4-mapped listener alone proves ownership.
        let empty_v4 = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";
        let mapped_owned = HashSet::from([99999u64]);
        assert!(linux_proc_net_tcp_lines_prove_ipv4_loopback_listener(
            empty_v4,
            Some(&tcp_v6_conflict),
            &mapped_owned,
            port
        ));
    }

    #[test]
    fn ambiguous_ipv6_scope_and_own_address_are_not_foreign_proof() {
        for row in [
            connection(7, "[fe80::1%13]:50000", "[fe80::2%13]:2222"),
            connection(7, "[fe80::1]:50000", "[fe80::2]:2222"),
            connection(7, "[2001:db8::1]:50000", "[2001:db8::2%13]:2222"),
            connection(7, "192.0.2.10:50000", "192.0.2.10:2222"),
        ] {
            assert!(!direct_foreign_peer(
                &[row],
                7,
                8877,
                2222,
                Some(row.remote),
                |_| { panic!("an ambiguous or own address cannot reach the bind proof") }
            ));
        }
    }

    #[test]
    fn a_reverse_forward_socket_cannot_supply_direct_ssh_evidence() {
        let socket = connection(7, "192.0.2.10:50000", "192.0.2.20:2222");
        let direct = b"debug1: Connecting to target.example [192.0.2.20] port 2222.\r\ndebug1: Connection established.\r\n";
        let proxied = b"debug1: Executing proxy command: exec configured-transport\r\ndebug1: Connecting to target.example [192.0.2.20] port 2222.\r\ndebug1: Connection established.\r\n";
        let direct_peer = match direct_ssh_peer_status_from_startup(direct) {
            SshStartupPeerStatus::Direct(peer) => Some(peer),
            other => panic!("expected direct peer, got {other:?}"),
        };
        assert_eq!(direct_peer, Some(socket.remote));
        assert!(direct_foreign_peer(
            &[socket],
            7,
            8877,
            2222,
            direct_peer,
            |_| false
        ));
        for trace in [proxied.as_slice(), b"debug1: Connection established.\n"] {
            let parsed = match direct_ssh_peer_status_from_startup(trace) {
                SshStartupPeerStatus::Direct(peer) => Some(peer),
                SshStartupPeerStatus::Pending | SshStartupPeerStatus::Disqualified => None,
            };
            assert!(!direct_foreign_peer(
                &[socket],
                7,
                8877,
                2222,
                parsed,
                |_| {
                    panic!("a socket uncorroborated by a direct SSH connection is insufficient")
                }
            ));
        }
        let different_peer = Some("192.0.2.30:2222".parse().unwrap());
        assert!(!direct_foreign_peer(
            &[socket],
            7,
            8877,
            2222,
            different_peer,
            |_| false
        ));
    }

    #[cfg(windows)]
    #[test]
    fn native_tcp_table_decodes_a_live_owned_connection() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        assert_native_owned_connection(listener);
    }

    #[cfg(windows)]
    #[test]
    fn native_tcp6_table_decodes_a_live_owned_connection() {
        match std::net::TcpListener::bind("[::1]:0") {
            Ok(listener) => assert_native_owned_connection(listener),
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::Unsupported | io::ErrorKind::AddrNotAvailable
                ) =>
            {
                eprintln!("IPv6 loopback unavailable: {err}");
            }
            Err(err) => panic!("bind IPv6 loopback: {err}"),
        }
    }

    #[cfg(windows)]
    fn assert_native_owned_connection(listener: std::net::TcpListener) {
        use std::net::TcpStream;

        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_accepted, _) = listener.accept().unwrap();
        let local = stream.local_addr().unwrap();
        let peer = stream.peer_addr().unwrap();
        let rows = tcp_connections().expect("the Windows TCP tables are readable");
        assert!(
            rows.iter().any(|row| !row.listening
                && row.pid == std::process::id()
                && row.local == local
                && row.remote == peer),
            "the actual established outbound socket must decode with its owner and exact endpoints"
        );
        assert!(
            rows.iter()
                .any(|row| row.listening && row.pid == std::process::id() && row.local == peer),
            "the actual listening socket must decode with its owner and local address"
        );
        assert!(address_may_be_local(peer));
    }
}
