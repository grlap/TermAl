//! Bulk session removal across rollback, retry and durable acknowledgement.

use super::*;

#[derive(Debug, Default, PartialEq, Eq)]
struct SessionRows {
    session: Option<String>,
    message: Option<String>,
    overview: Option<Vec<u8>>,
    prompt_history: Option<String>,
}

fn session_rows(connection: &rusqlite::Connection, id: &str) -> SessionRows {
    connection
        .query_row(
            "SELECT (SELECT value_json FROM sessions WHERE id = ?1),
                    (SELECT value_json FROM messages WHERE session_id = ?1 AND position = 0),
                    (SELECT value_blob FROM session_overviews WHERE session_id = ?1),
                    (SELECT value_json FROM session_prompt_histories WHERE session_id = ?1)",
            [id],
            |row| {
                Ok(SessionRows {
                    session: row.get(0)?,
                    message: row.get(1)?,
                    overview: row.get(2)?,
                    prompt_history: row.get(3)?,
                })
            },
        )
        .unwrap()
}

#[test]
fn bulk_session_removal_rolls_back_and_retries_before_acknowledging() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let mut fixture = FenceFixture::new();
    let ids = {
        let mut inner = fixture.inner.lock().unwrap();
        let cwd = fixture.root.path().to_string_lossy().into_owned();
        ["remove-first", "remove-second", "retain"].map(|name| {
            let id = inner
                .create_session(Agent::Codex, Some(name.into()), cwd.clone(), None, None)
                .session
                .id;
            let index = inner.find_session_index(&id).unwrap();
            push_message_on_record(
                inner.session_mut_by_index(index).unwrap(),
                Message::Text {
                    id: name.into(),
                    timestamp: "2026-11-01T00:00:00Z".into(),
                    author: Author::You,
                    text: name.into(),
                    expanded_text: None,
                    source: None,
                    attachments: Vec::new(),
                },
            );
            id
        })
    };
    let initial = fixture.collect();
    fixture.write(&initial).unwrap();
    let path = fixture.root.path().join("termal.sqlite");
    let before = {
        let connection = fixture.cache.connection.as_ref().unwrap();
        for id in &ids {
            // Legacy overview rows can still be present even though new writes leave them inert.
            connection
                .execute(
                    "INSERT INTO session_overviews(session_id, value_blob) VALUES(?1, X'0702')",
                    [id],
                )
                .unwrap();
        }
        let before = ids.each_ref().map(|id| session_rows(connection, id));
        for rows in &before {
            assert!(rows.session.is_some());
            assert!(rows.message.is_some());
            assert!(rows.overview.is_some());
            assert!(rows.prompt_history.is_some());
        }
        // The first DELETE and its cascades run before the second DELETE fails.
        connection
            .execute_batch(
                "CREATE TEMP TRIGGER fail_second_session_removal BEFORE DELETE ON sessions
                 WHEN (SELECT count(*) FROM sessions) = 2
                 BEGIN SELECT RAISE(ABORT, 'injected second session removal failure'); END;",
            )
            .unwrap();
        before
    };

    let registration = fixture.wait_record("bulk-session-removal");
    {
        let mut inner = fixture.inner.lock().unwrap();
        for id in &ids[..2] {
            let index = inner.find_session_index(id).unwrap();
            inner.remove_session_at(index).unwrap();
        }
    }
    let delta = collect_persist_delta_from_shared_state(&fixture.inner, initial.watermark);
    assert_eq!(delta.removed_session_ids.as_slice(), &ids[..2]);

    let failed = fixture.enqueue(PersistFenceTarget::WaitRegistration(registration.clone()));
    fixture.receive(false);
    let failure = fixture.write(&delta).unwrap_err();
    assert!(format!("{failure:#}").contains("injected second session removal failure"));
    assert!(matches!(
        poll(&failed),
        Some(Err(PersistFenceError::WriteFailed(_)))
    ));
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        assert_eq!(
            ids.each_ref().map(|id| session_rows(&connection, id)),
            before
        );
    }

    // The failed tick invalidates the writer connection, dropping its TEMP trigger.
    let retry = fixture.enqueue(PersistFenceTarget::WaitRegistration(registration));
    fixture.receive(false);
    let completion = Arc::clone(&retry.completion);
    let observed_commit = std::rc::Rc::new(std::cell::Cell::new(false));
    let in_hook = std::rc::Rc::clone(&observed_commit);
    crate::persist::PERSIST_MESSAGE_COMMIT_HOOK.with(|slot| {
        slot.replace(Some(Box::new(move || {
            assert_eq!(completion.poll_at(std::time::Instant::now()), None);
            in_hook.set(true);
        })));
    });
    let result = fixture.write(&delta);
    let _ = crate::persist::PERSIST_MESSAGE_COMMIT_HOOK.with(|slot| slot.take());
    result.unwrap();
    assert!(observed_commit.get());
    assert_eq!(poll(&retry), Some(Ok(())));

    let connection = fixture.cache.connection.as_ref().unwrap();
    let removal = connection
        .prepare_cached("DELETE FROM sessions WHERE id = ?1")
        .unwrap();
    // SQLite counts the cascade subprograms in Run as well as the parent DELETE.
    // A newly prepared statement would have no executions on this connection.
    assert!(removal.get_status(rusqlite::StatementStatus::Run) > 0);
    drop(removal);
    let FenceFixture { cache, root, .. } = fixture;
    drop(cache);

    let connection = rusqlite::Connection::open(root.path().join("termal.sqlite")).unwrap();
    for id in &ids[..2] {
        assert_eq!(session_rows(&connection, id), SessionRows::default());
    }
    assert_eq!(session_rows(&connection, &ids[2]), before[2]);
    let orphan_count: i64 = connection
        .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(orphan_count, 0);
}
