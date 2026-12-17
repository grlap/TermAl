use super::*;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc;

#[test]
fn sqlite_state_writer_wait_budget_panic_while_queued_cancels_ticket_for_later_writer() {
    let admission = Arc::new(SqliteStateWriterAdmission::default());
    let first_guard = lock_sqlite_state_writer(&admission);
    let issued_with_holder = sqlite_state_writer_issued_tickets(&admission);

    let result = catch_unwind(AssertUnwindSafe(|| {
        let _ = lock_sqlite_state_writer_with_wait(
            &admission,
            |ready| {
                assert!(!ready, "ticket behind held writer should not be ready");
                panic!("wait_budget unwind while queued");
            },
            || unreachable!("interval_elapsed must not run after wait_budget unwind"),
        );
    }));
    assert!(
        result.is_err(),
        "wait_budget panic should propagate to caller"
    );
    assert!(
        !admission.state.is_poisoned(),
        "wait_budget runs off the admission mutex and must not poison it"
    );

    let next_admission = admission.clone();
    let (next_acquired_tx, next_acquired_rx) = mpsc::channel();
    let next_thread = std::thread::spawn(move || {
        let _guard = lock_sqlite_state_writer(&next_admission);
        next_acquired_tx
            .send(())
            .expect("later writer observer should remain connected");
    });
    wait_for_sqlite_state_writer_issued_tickets(&admission, issued_with_holder + 2);

    drop(first_guard);
    next_acquired_rx
        .recv_timeout(crate::TEST_PHASE_DEADLOCK_GUARD)
        .expect("later writer should be admitted after queued wait_budget panic");
    next_thread.join().expect("later writer thread should join");
}

#[test]
fn sqlite_state_writer_wait_budget_panic_when_ready_advances_fifo_for_waiting_peer() {
    // Uncontended ready head unwind releases the slot immediately.
    let uncontended = SqliteStateWriterAdmission::default();
    let result = catch_unwind(AssertUnwindSafe(|| {
        let _ = lock_sqlite_state_writer_with_wait(
            &uncontended,
            |ready| {
                assert!(ready, "uncontended head ticket should be ready");
                panic!("wait_budget unwind when ready");
            },
            || unreachable!("interval_elapsed must not run when ready"),
        );
    }));
    assert!(result.is_err(), "ready wait_budget panic should propagate");
    assert!(
        !uncontended.state.is_poisoned(),
        "ready wait_budget panic must not poison admission mutex"
    );
    assert!(
        lock_sqlite_state_writer_for(&uncontended, Duration::ZERO).is_some(),
        "later writer should acquire immediately after uncontended ready wait_budget panic"
    );

    // Contended handoff where a later writer is already parked behind the
    // ticket that panics inside `wait_budget(true)`.
    let admission = Arc::new(SqliteStateWriterAdmission::default());
    let first_guard = lock_sqlite_state_writer(&admission);
    let issued_with_holder = sqlite_state_writer_issued_tickets(&admission);

    let (ready_entered_tx, ready_entered_rx) = mpsc::channel();
    let (panic_now_tx, panic_now_rx) = mpsc::channel();
    let panicker_admission = admission.clone();
    let panicker_thread = std::thread::spawn(move || {
        let result = catch_unwind(AssertUnwindSafe(|| {
            let _ = lock_sqlite_state_writer_with_wait(
                &panicker_admission,
                |ready| {
                    if !ready {
                        return Some(crate::TEST_PHASE_DEADLOCK_GUARD);
                    }
                    ready_entered_tx
                        .send(())
                        .expect("ready observer should remain connected");
                    panic_now_rx
                        .recv_timeout(crate::TEST_PHASE_DEADLOCK_GUARD)
                        .expect("test should release panicking ready callback");
                    panic!("wait_budget unwind after becoming head");
                },
                || unreachable!("interval_elapsed must not run before deadlock guard"),
            );
        }));
        assert!(
            result.is_err(),
            "contended ready wait_budget panic should propagate"
        );
    });
    wait_for_sqlite_state_writer_issued_tickets(&admission, issued_with_holder + 1);

    let next_admission = admission.clone();
    let (next_acquired_tx, next_acquired_rx) = mpsc::channel();
    let next_thread = std::thread::spawn(move || {
        let _guard = lock_sqlite_state_writer(&next_admission);
        next_acquired_tx
            .send(())
            .expect("parked later writer observer should remain connected");
    });
    wait_for_sqlite_state_writer_issued_tickets(&admission, issued_with_holder + 2);

    drop(first_guard);
    ready_entered_rx
        .recv_timeout(crate::TEST_PHASE_DEADLOCK_GUARD)
        .expect("panicking ticket should reach ready wait_budget after holder drops");
    assert!(
        matches!(next_acquired_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "later writer must still wait while head ticket is in wait_budget(true)"
    );

    panic_now_tx
        .send(())
        .expect("panicker should be waiting to unwind");
    panicker_thread
        .join()
        .expect("panicker thread should finish after catching unwind");
    assert!(
        !admission.state.is_poisoned(),
        "contended ready wait_budget panic must not poison admission mutex"
    );

    next_acquired_rx
        .recv_timeout(crate::TEST_PHASE_DEADLOCK_GUARD)
        .expect("parked later writer should be admitted after head wait_budget(true) unwind");
    next_thread.join().expect("later writer thread should join");
}

#[test]
fn sqlite_state_writer_interval_elapsed_panic_cancels_ticket_queued_and_at_head() {
    // Subcase A: `interval_elapsed` unwinds while the prior holder still owns
    // the head ticket; later writer acquires once the holder drops.
    let admission = Arc::new(SqliteStateWriterAdmission::default());
    let first_guard = lock_sqlite_state_writer(&admission);
    let issued_with_holder = sqlite_state_writer_issued_tickets(&admission);

    let result = catch_unwind(AssertUnwindSafe(|| {
        let _ = lock_sqlite_state_writer_with_wait(
            &admission,
            |ready| {
                assert!(!ready, "ticket behind held writer should not be ready");
                Some(Duration::ZERO)
            },
            || panic!("interval_elapsed unwind while queued"),
        );
    }));
    assert!(
        result.is_err(),
        "interval_elapsed panic while queued should propagate"
    );
    assert!(
        !admission.state.is_poisoned(),
        "interval_elapsed panic must not poison admission mutex"
    );

    let next_admission = admission.clone();
    let (next_acquired_tx, next_acquired_rx) = mpsc::channel();
    let next_thread = std::thread::spawn(move || {
        let _guard = lock_sqlite_state_writer(&next_admission);
        next_acquired_tx
            .send(())
            .expect("later writer observer should remain connected");
    });
    wait_for_sqlite_state_writer_issued_tickets(&admission, issued_with_holder + 2);

    drop(first_guard);
    next_acquired_rx
        .recv_timeout(crate::TEST_PHASE_DEADLOCK_GUARD)
        .expect("later writer should be admitted after queued interval_elapsed panic");
    next_thread.join().expect("later writer thread should join");

    // Subcase B: prior holder drops while `interval_elapsed` is executing so
    // the panicking ticket becomes the head before unwinding, with a later
    // writer already parked behind it.
    let head_admission = Arc::new(SqliteStateWriterAdmission::default());
    let head_holder = lock_sqlite_state_writer(&head_admission);
    let head_issued = sqlite_state_writer_issued_tickets(&head_admission);

    let (in_interval_tx, in_interval_rx) = mpsc::channel();
    let (panic_now_tx, panic_now_rx) = mpsc::channel();
    let panicker_admission = head_admission.clone();
    let panicker_thread = std::thread::spawn(move || {
        let result = catch_unwind(AssertUnwindSafe(|| {
            let _ = lock_sqlite_state_writer_with_wait(
                &panicker_admission,
                |ready| {
                    assert!(!ready, "ticket should enter wait before holder drops");
                    Some(Duration::ZERO)
                },
                || {
                    in_interval_tx
                        .send(())
                        .expect("interval observer should remain connected");
                    panic_now_rx
                        .recv_timeout(crate::TEST_PHASE_DEADLOCK_GUARD)
                        .expect("test should release panicking interval_elapsed");
                    panic!("interval_elapsed unwind after becoming head");
                },
            );
        }));
        assert!(
            result.is_err(),
            "interval_elapsed panic at head should propagate"
        );
    });
    in_interval_rx
        .recv_timeout(crate::TEST_PHASE_DEADLOCK_GUARD)
        .expect("panicker should enter interval_elapsed");

    let parked_admission = head_admission.clone();
    let (parked_acquired_tx, parked_acquired_rx) = mpsc::channel();
    let parked_thread = std::thread::spawn(move || {
        let _guard = lock_sqlite_state_writer(&parked_admission);
        parked_acquired_tx
            .send(())
            .expect("parked writer observer should remain connected");
    });
    wait_for_sqlite_state_writer_issued_tickets(&head_admission, head_issued + 2);

    // Holder drops while panicker is inside `interval_elapsed`; the panicker's
    // ticket is now `serving_ticket`, so the parked writer remains blocked
    // until `PendingSqliteStateWriterTicket::drop` cancels and wakes it.
    drop(head_holder);
    assert!(
        matches!(
            parked_acquired_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ),
        "parked writer must wait until the panicking head ticket unwinds"
    );

    panic_now_tx
        .send(())
        .expect("panicker should be waiting to unwind in interval_elapsed");
    panicker_thread
        .join()
        .expect("panicker thread should finish after catching unwind");
    assert!(
        !head_admission.state.is_poisoned(),
        "head interval_elapsed panic must not poison admission mutex"
    );

    parked_acquired_rx
        .recv_timeout(crate::TEST_PHASE_DEADLOCK_GUARD)
        .expect("parked writer should be admitted after head interval_elapsed unwind");
    parked_thread
        .join()
        .expect("parked writer thread should join");
}
