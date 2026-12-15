// Private bounded control-child stderr capture. Only fixed classes and scalar
// metadata escape; it owns no protocol, authority, retry or cleanup decision.

use crate::engram::host_adapter::EngramTransportError;
use std::sync::{Arc, Condvar, Mutex};
const ENGRAM_CONTROL_STDERR_BYTES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EngramControlStderrObservation {
    pub(crate) class: &'static str,
    observed_bytes: u64,
    pub(crate) retained_bytes: usize,
    pub(crate) complete: bool,
    pub(crate) read_failed: bool,
}

impl Default for EngramControlStderrObservation {
    fn default() -> Self {
        Self {
            class: "unknown",
            observed_bytes: 0,
            retained_bytes: 0,
            complete: false,
            read_failed: false,
        }
    }
}

#[derive(Default)]
struct EngramControlStderrInner {
    observation: Mutex<EngramControlStderrObservation>,
    finished: Condvar,
}

#[derive(Clone, Default)]
pub(crate) struct EngramControlStderr(Arc<EngramControlStderrInner>);

impl EngramControlStderr {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn snapshot(&self) -> EngramControlStderrObservation {
        self.0
            .observation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn wait_until_finished(&self, deadline: std::time::Instant) {
        self.wait_until_finished_inner(deadline, None);
    }

    fn wait_until_finished_inner(
        &self,
        deadline: std::time::Instant,
        mut on_waiting: Option<std::sync::mpsc::Sender<()>>,
    ) {
        let mut guard = self
            .0
            .observation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !guard.complete && !guard.read_failed {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            if let Some(signal) = on_waiting.take() {
                let _ = signal.send(());
            }
            let (next_guard, timeout) = self
                .0
                .finished
                .wait_timeout(guard, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard = next_guard;
            if timeout.timed_out() {
                break;
            }
        }
    }
}

impl EngramControlStderrObservation {
    pub(crate) fn summary(&self) -> String {
        format!(
            "stderr class={}; observedBytes={}; retainedBytes={}; truncated={}; complete={}; readFailed={}",
            self.class,
            self.observed_bytes,
            self.retained_bytes,
            self.observed_bytes > self.retained_bytes as u64,
            self.complete,
            self.read_failed
        )
    }
}

fn engram_control_stderr_class(bytes: &[u8]) -> &'static str {
    let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
    if text.contains("panicked at") || text.contains("fatal runtime error") {
        "panic"
    } else if text.contains("database is locked") || text.contains("sqlite_busy") {
        "storeBusy"
    } else if text.contains("database disk image is malformed") || text.contains("sqlite_corrupt") {
        "storeCorrupt"
    } else if text.contains("permission denied") || text.contains("access is denied") {
        "permission"
    } else if text.contains("broken pipe") || text.contains("unexpected eof") {
        "io"
    } else if text.contains("unrecognized subcommand") || text.contains("unexpected argument") {
        "usage"
    } else {
        "unknown"
    }
}

pub(crate) fn read_engram_control_stderr(
    mut pipe: impl std::io::Read,
    observation: &EngramControlStderr,
) {
    // Raw text is private to this reader, never Debug/serialized or inherited.
    // Keep draining after the bound so stderr cannot block the control child.
    let mut tail = Vec::with_capacity(ENGRAM_CONTROL_STDERR_BYTES);
    let mut chunk = [0; 1024];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => {
                observation
                    .0
                    .observation
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .complete = true;
                observation.0.finished.notify_all();
                return;
            }
            Ok(count) => {
                let discard = (tail.len() + count).saturating_sub(ENGRAM_CONTROL_STDERR_BYTES);
                tail.drain(..discard);
                tail.extend_from_slice(&chunk[..count]);
                let class = engram_control_stderr_class(&tail);
                let mut seen = observation
                    .0
                    .observation
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                seen.observed_bytes = seen.observed_bytes.saturating_add(count as u64);
                seen.retained_bytes = tail.len();
                if class != "unknown" {
                    seen.class = class;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                observation
                    .0
                    .observation
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .read_failed = true;
                observation.0.finished.notify_all();
                return;
            }
        }
    }
}

impl EngramTransportError {
    pub(crate) fn with_control_stderr(mut self, observation: &EngramControlStderr) -> Self {
        let seen = observation.snapshot();
        self.message.push_str("; ");
        self.message.push_str(&seen.summary());
        self
    }
}

#[cfg(test)]
mod engram_control_stderr_tests {
    use super::*;

    #[test]
    fn control_stderr_drains_past_the_bound_without_exposing_private_text() {
        let mut bytes = vec![b'x'; ENGRAM_CONTROL_STDERR_BYTES * 4];
        bytes.extend_from_slice(
            b"thread 'private' panicked at PRIVATE_PATH token=PRIVATE_TOKEN PRIVATE_REQUEST",
        );
        let count = bytes.len();
        let mut pipe = std::io::Cursor::new(bytes);
        let seen = EngramControlStderr::new();
        read_engram_control_stderr(&mut pipe, &seen);
        assert_eq!(
            pipe.position(),
            count as u64,
            "keep draining beyond retained storage"
        );
        let observation = seen.snapshot();
        assert_eq!(observation.observed_bytes, count as u64);
        assert_eq!(observation.retained_bytes, ENGRAM_CONTROL_STDERR_BYTES);
        assert_eq!(
            observation.class, "panic",
            "recognize a diagnostic arriving after the bound"
        );
        assert!(observation.complete);
        assert!(!observation.read_failed);
        let error = EngramTransportError::transport("Engram control reached EOF before replying")
            .with_control_stderr(&seen);
        assert!(error.message.contains("truncated=true"));
        for text in [error.message.clone(), format!("{error:?}")] {
            for secret in ["PRIVATE_PATH", "PRIVATE_TOKEN", "PRIVATE_REQUEST"] {
                assert!(!text.contains(secret));
            }
        }
    }

    #[test]
    fn control_stderr_distinguishes_empty_completion_from_a_read_failure() {
        let seen = EngramControlStderr::new();
        read_engram_control_stderr(std::io::empty(), &seen);
        let empty = seen.snapshot();
        assert!(empty.complete);
        assert_eq!(empty.observed_bytes, 0);
        assert_eq!(empty.class, "unknown");
        struct FailedPipe;
        impl std::io::Read for FailedPipe {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("PRIVATE_READ_ERROR"))
            }
        }
        let failed = EngramControlStderr::new();
        read_engram_control_stderr(FailedPipe, &failed);
        let observation = failed.snapshot();
        assert!(!observation.complete);
        assert!(observation.read_failed);
        assert_eq!(observation.observed_bytes, 0);
        assert!(!observation.summary().contains("PRIVATE_READ_ERROR"));
    }

    #[test]
    fn control_stderr_wait_until_finished_wakes_on_completion() {
        use crate::session::TEST_PHASE_DEADLOCK_GUARD;
        use std::sync::mpsc;

        struct ChannelPipe {
            chunks: mpsc::Receiver<Vec<u8>>,
            started: Option<mpsc::Sender<()>>,
        }

        impl std::io::Read for ChannelPipe {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if let Some(started) = self.started.take() {
                    let _ = started.send(());
                }
                match self.chunks.recv() {
                    Ok(chunk) => {
                        let count = chunk.len().min(buf.len());
                        buf[..count].copy_from_slice(&chunk[..count]);
                        Ok(count)
                    }
                    Err(_) => Ok(0),
                }
            }
        }

        let seen = EngramControlStderr::new();
        let reader_seen = seen.clone();
        let (chunk_tx, chunk_rx) = mpsc::channel();
        let (started_tx, started_rx) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            read_engram_control_stderr(
                ChannelPipe {
                    chunks: chunk_rx,
                    started: Some(started_tx),
                },
                &reader_seen,
            );
        });
        started_rx
            .recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
            .expect("stderr reader should start");
        let waiter_seen = seen.clone();
        let (waiting_tx, waiting_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            // Deadline well past the deadlock guard so missing notify_all fails
            // on the outer guard instead of returning after a short timeout.
            waiter_seen.wait_until_finished_inner(
                std::time::Instant::now() + TEST_PHASE_DEADLOCK_GUARD * 4,
                Some(waiting_tx),
            );
            let _ = done_tx.send(waiter_seen.snapshot());
        });
        waiting_rx
            .recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
            .expect("waiter should enter condvar wait before EOF");
        chunk_tx
            .send(b"thread 'child' panicked at late".to_vec())
            .unwrap();
        drop(chunk_tx);
        let snapshot = done_rx
            .recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
            .expect("waiter must wake on EOF notification before deadlock guard");
        waiter.join().expect("waiter thread should exit cleanly");
        reader.join().expect("reader should exit on EOF");
        assert!(snapshot.complete);
        assert_eq!(snapshot.class, "panic");
        assert_eq!(snapshot.observed_bytes, 31);
    }
}
