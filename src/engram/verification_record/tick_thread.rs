// The thread that drives the verification-record tick: it calls the pass
// (tick.rs) with the tick budget, sleeps two seconds and calls it again,
// until the host shuts down, keeping one cursor across the passes. The
// function that starts the thread is not compiled under test; tests call
// the pass directly.

#[cfg(not(test))]
use crate::engram::verification_record::cursor::EngramVerificationRecordCursor;
#[cfg(not(test))]
use crate::engram::verification_record::tick::ENGRAM_VERIFICATION_RECORD_TICK_BUDGET;
use crate::state::AppState;
#[cfg(not(test))]
use std::time::Duration;

#[cfg(not(test))]
const ENGRAM_VERIFICATION_TICK_INTERVAL: Duration = Duration::from_secs(2);

impl AppState {
    #[cfg(not(test))]
    pub(crate) fn spawn_engram_verification_ticks(&self) {
        let state = self.clone();
        let shutdown = self.subscribe_shutdown_signal();
        let spawned = std::thread::Builder::new()
            .name("termal-engram-verification-records".to_owned())
            .spawn(move || {
                let mut cursor = EngramVerificationRecordCursor::default();
                while !*shutdown.borrow() {
                    state.engram_verification_records_tick_from(
                        ENGRAM_VERIFICATION_RECORD_TICK_BUDGET,
                        &|| *shutdown.borrow(),
                        &mut cursor,
                    );
                    std::thread::sleep(ENGRAM_VERIFICATION_TICK_INTERVAL);
                }
            });
        if let Err(err) = spawned {
            eprintln!("engram> failed to start the verification records tick: {err}");
        }
    }
}
