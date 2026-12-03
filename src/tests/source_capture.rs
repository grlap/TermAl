use super::*;

fn take_capture_thread(owner: &CaptureLifetime) -> std::thread::JoinHandle<()> {
    owner
        .state
        .lock()
        .unwrap()
        .workers
        .pop()
        .expect("capture started")
        .thread
}

#[test]
fn a_bounded_capture_counts_live_threads_and_refuses_past_the_limit() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let live = Arc::new(AtomicUsize::new(0));
    let owner = Arc::new(CaptureLifetime::default());
    let budget = Duration::ZERO;
    // Two captures that stall until released overrun their budget: nothing
    // is returned, and their threads stay counted while they live.
    let mut releases = Vec::new();
    for _ in 0..2 {
        let (release, stalled) = std::sync::mpsc::channel::<()>();
        releases.push(release);
        let (started, parked) = std::sync::mpsc::channel();
        let revision = bounded_source_capture(&live, &owner, 2, budget, move || {
            started.send(()).unwrap();
            let _ = stalled.recv();
            Some("late".to_owned())
        });
        assert_eq!(revision, None, "an overrun capture declares nothing");
        parked.recv().expect("expired worker still owns a slot");
    }
    assert_eq!(live.load(Ordering::SeqCst), 2);
    // Both original handles are owned and parked until the releases drop.
    let parked_ids: Vec<_> = owner
        .state
        .lock()
        .unwrap()
        .workers
        .iter()
        .map(|worker| worker.thread.thread().id())
        .collect();
    assert_eq!(parked_ids.len(), 2);
    let refused = bounded_source_capture(&live, &owner, 2, budget, || {
        Some("unexpected third worker".to_owned())
    });
    let workers = std::mem::take(&mut owner.state.lock().unwrap().workers);
    let registered_ids: Vec<_> = workers
        .iter()
        .map(|worker| worker.thread.thread().id())
        .collect();
    drop(releases);
    for worker in workers {
        worker.thread.join().expect("released worker completed");
    }
    assert_eq!(refused, None);
    assert_eq!(
        registered_ids, parked_ids,
        "a full owner must not spawn a third worker"
    );
    assert_eq!(live.load(Ordering::SeqCst), 0);
    // The scripted receive waits for the result. Join before reading the count.
    let _clock = SourceTestClock::frozen();
    let taken = bounded_source_capture(&live, &owner, 2, budget, || Some("captured".to_owned()));
    assert_eq!(taken.as_deref(), Some("captured"));
    take_capture_thread(&owner)
        .join()
        .expect("capture completed");
    assert_eq!(live.load(Ordering::SeqCst), 0);
}

#[test]
fn a_bounded_capture_that_panics_is_uncounted() {
    let _clock = SourceTestClock::frozen();
    let owner = Arc::new(CaptureLifetime::default());
    let live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let revision: Option<String> = bounded_source_capture(&live, &owner, 1, Duration::ZERO, || {
        panic!("a capture that panics")
    });
    assert_eq!(revision, None);
    assert!(
        take_capture_thread(&owner).join().is_err(),
        "worker panicked"
    );
    assert_eq!(live.load(std::sync::atomic::Ordering::SeqCst), 0);
    // The one slot is free again.
    let taken = bounded_source_capture(&live, &owner, 1, Duration::ZERO, || {
        Some("after".to_owned())
    });
    assert_eq!(taken.as_deref(), Some("after"));
    take_capture_thread(&owner)
        .join()
        .expect("replacement capture completed");
    assert_eq!(live.load(std::sync::atomic::Ordering::SeqCst), 0);
}
