use super::{runtime_observation_session_entry_is_durable, runtime_observation_session_row};
use crate::TEST_PHASE_DEADLOCK_GUARD;
use crate::persist::{
    lock_sqlite_state_writer, lock_sqlite_state_writer_for, sqlite_state_write_lock,
    sqlite_state_writer_issued_tickets, wait_for_sqlite_state_writer_issued_tickets,
};
use crate::test_support::temp_root::TestTempRoot;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::fmt::Debug;
use std::path::Path;
use std::sync::mpsc;
use std::thread;

const SESSION_ID: &str = "session-readback";
const CLOSING_JOBS: &str = "engramUnadmittedClosingJobs";
const REPORTS: &str = "engramUnadmittedReports";

fn session_row(version: u32) -> Value {
    json!({
        (CLOSING_JOBS): [{"version": version}],
        (REPORTS): [{"version": version}],
    })
}

fn create_session_row(connection: &Connection) {
    connection
        .execute_batch("CREATE TABLE sessions (id TEXT PRIMARY KEY, value_json TEXT NOT NULL)")
        .unwrap();
    connection
        .execute(
            "INSERT INTO sessions (id, value_json) VALUES (?1, ?2)",
            params![SESSION_ID, session_row(1).to_string()],
        )
        .unwrap();
}

fn write_session_row(connection: &Connection, version: u32) {
    assert_eq!(
        connection
            .execute(
                "UPDATE sessions SET value_json = ?1 WHERE id = ?2",
                params![session_row(version).to_string(), SESSION_ID],
            )
            .unwrap(),
        1
    );
}

enum ReadbackProgress<T> {
    Queued,
    Complete(T),
}

fn assert_readback_between_writes<T>(
    readback: impl FnOnce(&Path) -> T + Send + 'static,
    expected: T,
) where
    T: Debug + PartialEq + Send + 'static,
{
    let root = TestTempRoot::create("termal-observation-readback");
    let path = root.database_path();
    let mut connection = Connection::open(&path).unwrap();
    connection
        .pragma_update(None, "journal_mode", "WAL")
        .unwrap();
    create_session_row(&connection);

    let admission = sqlite_state_write_lock(&path);
    let holder = lock_sqlite_state_writer(&admission);
    let next_ticket = sqlite_state_writer_issued_tickets(&admission) + 1;
    let transaction = connection.transaction().unwrap();
    write_session_row(&transaction, 2);

    let (events, progress) = mpsc::channel();
    let observer_events = events.clone();
    let observer_admission = admission.clone();
    let observer = thread::spawn(move || {
        wait_for_sqlite_state_writer_issued_tickets(&observer_admission, next_ticket);
        observer_events.send(ReadbackProgress::Queued).unwrap();
    });
    let reader_path = path.clone();
    let reader = thread::spawn(move || {
        events
            .send(ReadbackProgress::Complete(readback(&reader_path)))
            .unwrap();
    });
    let first = progress
        .recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
        .expect("readback must enter the ticket queue or return a result");
    let reader_queued = matches!(first, ReadbackProgress::Queued);

    // In the broken case, this writer issues the ticket that releases the
    // observer. In the fixed case, it joins behind the queued reader.
    let writer_path = path.clone();
    let writer_admission = admission.clone();
    let (writer_finished, writer_done) = mpsc::channel();
    let writer = thread::spawn(move || {
        let _ticket = lock_sqlite_state_writer(&writer_admission);
        let connection = Connection::open(writer_path).unwrap();
        write_session_row(&connection, 3);
        writer_finished.send(()).unwrap();
    });
    wait_for_sqlite_state_writer_issued_tickets(&admission, next_ticket + u64::from(reader_queued));
    transaction.commit().unwrap();
    drop(holder);

    let after_commit = progress
        .recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
        .expect("readback or its observer must finish after the first writer commits");
    writer_done
        .recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
        .expect("the writer queued after the readback must commit");
    observer.join().unwrap();
    reader.join().unwrap();
    writer.join().unwrap();
    let ReadbackProgress::Queued = first else {
        panic!("readback completed while the first writer still held the ticket");
    };
    let ReadbackProgress::Complete(actual) = after_commit else {
        panic!("readback did not return after the first writer released its ticket");
    };
    assert_eq!(actual, expected);
    assert_eq!(
        runtime_observation_session_row(&path, SESSION_ID).unwrap(),
        Some(session_row(3)),
    );
}

#[test]
fn exact_entry_readback_waits_for_the_writer_and_checks_the_committed_version() {
    assert_readback_between_writes(
        |path| {
            (
                runtime_observation_session_entry_is_durable(
                    path,
                    SESSION_ID,
                    CLOSING_JOBS,
                    &json!({"version": 2}),
                )
                .unwrap(),
                runtime_observation_session_entry_is_durable(
                    path,
                    SESSION_ID,
                    REPORTS,
                    &json!({"version": 4}),
                )
                .unwrap(),
            )
        },
        (true, false),
    );
}

#[test]
fn naming_readback_waits_for_the_writer_and_reads_one_committed_row() {
    assert_readback_between_writes(
        |path| runtime_observation_session_row(path, SESSION_ID).unwrap(),
        Some(session_row(2)),
    );
}

#[test]
fn observation_readback_query_error_leaves_the_ticket_available_for_a_write() {
    let root = TestTempRoot::create("termal-observation-readback-error");
    let path = root.database_path();
    let connection = Connection::open(&path).unwrap();
    let admission = sqlite_state_write_lock(&path);
    assert!(runtime_observation_session_row(&path, SESSION_ID).is_err());
    drop(
        lock_sqlite_state_writer_for(&admission, TEST_PHASE_DEADLOCK_GUARD)
            .expect("the failed naming readback must release its ticket"),
    );
    assert!(
        runtime_observation_session_entry_is_durable(
            &path,
            SESSION_ID,
            REPORTS,
            &json!({"version": 1}),
        )
        .is_err()
    );

    let holder = lock_sqlite_state_writer_for(&admission, TEST_PHASE_DEADLOCK_GUARD)
        .expect("the failed entry readback must release its ticket");
    create_session_row(&connection);
    drop(holder);

    assert_eq!(
        runtime_observation_session_row(&path, SESSION_ID).unwrap(),
        Some(session_row(1)),
    );
    assert_eq!(
        runtime_observation_session_row(&path, "missing").unwrap(),
        None
    );
}
