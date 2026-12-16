// Split out of persist/mod.rs: owns normalized session loading and quarantine,
// prompt-history reads, retained transcript tails, cursors and pages.
// Does not own connection/snapshot lifetimes, global metadata adoption,
// delegation loading, schema maintenance or persistence transactions.

use super::{SQLITE_SESSION_TAIL_MESSAGES, open_sqlite_state_read_connection};
use crate::MessageSequence;
use crate::cold_transcript::{
    DelegationLinkCut, persisted_session_transcript_starts_cold, start_persisted_session_cold,
};
use crate::engram::session_obligations::EngramSessionObligationLedger;
use crate::messages::{
    SESSION_IN_MEMORY_MESSAGE_MAX_BYTES, normalize_prompt_history, prefix_eviction_count_for_budget,
};
use crate::persist::validate_sqlite_checkpoint_mirror;
use crate::persist::{BootStateLoadPhase, BootStateLoadTimings};
use crate::persist::{
    PersistedSessionRecord, normalize_persisted_session_prompt_history,
    validate_persisted_session_fields, validate_remote_proxy_identity,
};
use crate::state::delegation_id_from_message_marker;
use crate::test_run::{TestRunCardRef, TestRunCardSnapshot, TestRunState};
use crate::wire::{Message, SessionStatus};
use anyhow::{Context, Result, bail};
use rusqlite::OptionalExtension;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path as FsPath;

#[cfg(test)]
pub(crate) fn load_session_records_from_sqlite(
    connection: &rusqlite::Connection,
    path: &FsPath,
) -> Result<Vec<PersistedSessionRecord>> {
    load_session_records_from_sqlite_with_skipped(connection, path).map(|(records, _, _)| records)
}

#[cfg(test)]
pub(crate) fn load_session_records_from_sqlite_with_skipped(
    connection: &rusqlite::Connection,
    path: &FsPath,
) -> Result<(Vec<PersistedSessionRecord>, BTreeSet<String>, usize)> {
    load_session_records_from_sqlite_with_skipped_and_timings(
        connection,
        path,
        &mut BootStateLoadTimings::new(false),
        None,
        None,
    )
    .map(|loaded| (loaded.records, loaded.quarantined_ids, loaded.skipped))
}

/// Durable card metadata preserved for a terminal test-run card that sits
/// outside the loaded resident window after boot (either a finished cold child
/// whose transcript starts unloaded, or a durable `Passed` card verified from
/// its `Message::TestRun` row right before boot byte-eviction).
pub(super) struct VerifiedColdTerminalCard {
    pub(super) run_id: String,
    pub(super) started_at: Option<String>,
    pub(super) snapshot: Option<TestRunCardSnapshot>,
}

pub(super) struct BootLoadedSessions {
    pub(super) records: Vec<PersistedSessionRecord>,
    pub(super) quarantined_ids: BTreeSet<String>,
    pub(super) skipped: usize,
    pub(super) cold_terminal_cards: Vec<VerifiedColdTerminalCard>,
}

/// What boot knows before delegation rows load: their links, the sessions
/// that own a live test-run card, and indexed cards keyed by session and
/// message id so byte-eviction verifies durable card bodies before dropping.
pub(super) struct ColdTranscriptBoot<'a> {
    pub(super) links: &'a DelegationLinkCut,
    pub(super) card_owner_sessions: &'a HashSet<String>,
    pub(super) indexed_cards_by_session:
        &'a HashMap<&'a str, HashMap<&'a str, (&'a str, &'a TestRunCardRef)>>,
}

// SQLite can see a mirror in a row serde rejects (including deep JSON),
// or match a label that serde considers distinct. It also reads the first
// duplicate even when serde kept a final null. Check the stored cell before
// quarantine whenever the decoded keys cannot rule out a match.
fn validate_boot_checkpoint_cell(
    connection: &rusqlite::Connection,
    row: &rusqlite::Row<'_>,
    ledger: &EngramSessionObligationLedger,
) -> Result<()> {
    let mut extract = connection.prepare_cached(
        "SELECT json_extract(?1, '$.engramCheckpointOperation')
         WHERE CASE WHEN json_valid(?1) THEN json_type(?1, '$.engramCheckpointOperation') END != 'null'",
    )?;
    #[cfg(test)]
    TEST_BOOT_CHECKPOINT_CELLS.with(|count| count.set(count.get() + 1));
    let stored = row.get_ref(1)?;
    if let Some(encoded) = extract
        .query_row([stored], |cell| cell.get::<_, String>(0))
        .optional()?
    {
        validate_sqlite_checkpoint_mirror(&row.get::<_, String>(0)?, &encoded, ledger)?;
    }
    Ok(())
}

pub(super) fn load_session_records_from_sqlite_with_skipped_and_timings(
    connection: &rusqlite::Connection,
    path: &FsPath,
    timings: &mut BootStateLoadTimings,
    cold: Option<&ColdTranscriptBoot<'_>>,
    ledger: Option<&EngramSessionObligationLedger>,
) -> Result<BootLoadedSessions> {
    let mut statement = connection
        .prepare("SELECT id, value_json FROM sessions ORDER BY rowid")
        .with_context(|| format!("failed to prepare session load from `{}`", path.display()))?;
    #[cfg(test)]
    TEST_BOOT_SESSION_QUERIES.with(|count| count.set(count.get() + 1));
    let mut rows = statement.query([]).with_context(|| {
        format!(
            "failed to query persisted sessions from `{}`",
            path.display()
        )
    })?;
    let mut records = Vec::new();
    let mut quarantined_ids = BTreeSet::new();
    let mut cold_terminal_cards = Vec::new();
    let mut skipped = 0;
    let mut missing_history_count = 0;
    let mut missing_history_sample = Vec::new();
    while let Some(row) = rows.next()? {
        let fields = row
            .get::<_, String>(0)
            .and_then(|id| row.get::<_, String>(1).map(|encoded| (id, encoded)));
        let (session_id, encoded) = match fields {
            Ok(row) => row,
            Err(err) => {
                if let Some(ledger) = ledger {
                    validate_boot_checkpoint_cell(connection, row, ledger)?;
                }
                skipped += 1;
                eprintln!(
                    "persist> skipping unreadable session row from `{}`: {err:#}",
                    path.display()
                );
                continue;
            }
        };
        let decoded = {
            let _decode_timing = timings.scoped(BootStateLoadPhase::SessionDecode);
            let decoded = serde_json::from_str::<PersistedSessionRecord>(&encoded);
            if let Some(ledger) = ledger
                && decoded.as_ref().map_or(
                    true,
                    PersistedSessionRecord::may_have_sqlite_checkpoint_mirror,
                )
            {
                validate_boot_checkpoint_cell(connection, row, ledger)?;
            }
            decoded
                .with_context(|| format!("failed to parse persisted session `{session_id}`"))
                .and_then(|mut record| {
                    record.loaded_from_sqlite = true;
                    if record.session.id != session_id {
                        bail!(
                            "row id `{session_id}` does not match embedded id `{}`",
                            record.session.id
                        );
                    }
                    normalize_persisted_session_prompt_history(&mut record.session);
                    validate_persisted_session_fields(
                        &record.session,
                        record.external_session_id.as_deref(),
                    )
                    .with_context(|| {
                        format!("persisted session `{session_id}` failed validation")
                    })?;
                    validate_remote_proxy_identity(
                        record.remote_id.as_deref(),
                        record.remote_session_id.as_deref(),
                    )
                    .with_context(|| {
                        format!(
                            "persisted session `{session_id}` has invalid remote proxy identity"
                        )
                    })?;
                    Ok(record)
                })
        };
        let loaded_record =
            (|| -> Result<(PersistedSessionRecord, bool, Vec<VerifiedColdTerminalCard>)> {
                let mut record = decoded?;
                let mut session_cold_terminal_cards = Vec::new();
                // A finished delegation child reads no transcript row here; its
                // tail, history and result output are read from SQLite on demand,
                // and that read refuses a missing position, a body that does not
                // parse or a mismatched id, as a loaded tail's check does at boot.
                if cold.is_some_and(|cold| {
                    persisted_session_transcript_starts_cold(
                        &record,
                        cold.links,
                        cold.card_owner_sessions,
                    )
                }) {
                    start_persisted_session_cold(&mut record);
                    if let Some(session_cards) = cold
                        .and_then(|cold| cold.indexed_cards_by_session.get(record.session.id.as_str()))
                    {
                        for &(run_id, card) in session_cards.values() {
                            if card.terminal {
                                session_cold_terminal_cards.push(VerifiedColdTerminalCard {
                                    run_id: run_id.to_owned(),
                                    started_at: card.started_at.clone(),
                                    snapshot: None,
                                });
                            }
                        }
                    }
                } else {
                    // Keep the full 64-message boot tail when a session has an
                    // open delegation link, or when the prepass did not run so
                    // those links cannot be proven absent. Live or failed
                    // test-run cards inside the byte-eviction prefix are held
                    // individually by `load_persisted_session_tail_with_card_check`
                    // after inspecting their durable bodies, so cards older than
                    // the 64-message tail never disable boot byte trimming.
                    let hold_boot_tail = cold.map_or(true, |cold| {
                        cold.links.has_open_link(&record.session.id)
                    });
                    let indexed_session_cards = cold.and_then(|cold| {
                        cold.indexed_cards_by_session
                            .get(record.session.id.as_str())
                    });
                    let started = timings.start();
                    let tail = load_persisted_session_tail_with_card_check(
                        connection,
                        path,
                        &mut record,
                        SESSION_IN_MEMORY_MESSAGE_MAX_BYTES,
                        hold_boot_tail,
                        indexed_session_cards,
                    );
                    timings.finish(BootStateLoadPhase::TranscriptTails, started);
                    #[cfg(test)]
                    BOOT_TAIL_LOADS.with(|loads| loads.borrow_mut().push(session_id.clone()));
                    session_cold_terminal_cards = tail?;
                }
                let started = timings.start();
                let history = load_persisted_prompt_history(connection, path, &mut record);
                timings.finish(BootStateLoadPhase::PromptHistories, started);
                let missing_history = history?;
                Ok((record, missing_history, session_cold_terminal_cards))
            })();
        match loaded_record {
            Ok((record, missing_history, session_cold_terminal_cards)) => {
                if missing_history {
                    missing_history_count += 1;
                    if missing_history_sample.len() < 5 {
                        missing_history_sample.push(session_id);
                    }
                }
                records.push(record);
                cold_terminal_cards.extend(session_cold_terminal_cards);
            }
            Err(err) => {
                skipped += 1;
                quarantined_ids.insert(session_id.clone());
                eprintln!("persist> skipping invalid session `{session_id}`: {err:#}");
            }
        }
    }
    if missing_history_count > 0 {
        // Delta persistence need not write an empty history row: empty/oversized
        // prompts, non-Text messages and partial-window updates can leave
        // its independent mutation stamp unchanged. Report one neutral summary
        // for missing history on nonempty transcripts, without classifying or
        // scanning their bodies. Never reconstruct composer history from text.
        if missing_history_count > missing_history_sample.len() {
            missing_history_sample.push("…".to_owned());
        }
        eprintln!(
            "persist> history info: loaded empty composer history for {missing_history_count} session(s) with persisted messages and no normalized history row; sessions=[{}], store=`{}`; this can be normal when no eligible composer prompts were recorded (for example empty or oversized prompts, non-text messages or partial-window updates); transcript contents are not composer-history authority",
            missing_history_sample.join(", "),
            path.display()
        );
    }
    Ok(BootLoadedSessions {
        records,
        quarantined_ids,
        skipped,
        cold_terminal_cards,
    })
}

fn load_persisted_prompt_history(
    connection: &rusqlite::Connection,
    path: &FsPath,
    record: &mut PersistedSessionRecord,
) -> Result<bool> {
    let stored_history = connection
        .query_row(
            "SELECT value_json
             FROM session_prompt_histories
             WHERE session_id = ?1",
            rusqlite::params![record.session.id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .with_context(|| {
            format!(
                "failed to load persisted prompt history for `{}` from `{}`",
                record.session.id,
                path.display()
            )
        })?;
    let mut missing_history_with_messages = false;
    record.session.prompt_history = match stored_history {
        Some(encoded) => normalize_prompt_history(
            serde_json::from_str::<Vec<String>>(&encoded).with_context(|| {
                format!(
                    "failed to parse persisted prompt history for `{}`",
                    record.session.id
                )
            })?,
        ),
        None => {
            // The stored message count says whether the session has a
            // transcript, rows older than the loaded tail included, without
            // touching the transcript table.
            missing_history_with_messages = record.session.message_count > 0;
            Vec::new()
        }
    };
    Ok(missing_history_with_messages)
}

#[cfg(test)]
pub(crate) fn load_persisted_session_tail(
    connection: &rusqlite::Connection,
    path: &FsPath,
    record: &mut PersistedSessionRecord,
) -> Result<()> {
    load_persisted_session_tail_with_byte_budget(
        connection,
        path,
        record,
        SESSION_IN_MEMORY_MESSAGE_MAX_BYTES,
        false,
    )
}

#[cfg(test)]
pub(crate) fn load_persisted_session_tail_with_byte_budget(
    connection: &rusqlite::Connection,
    path: &FsPath,
    record: &mut PersistedSessionRecord,
    max_bytes: usize,
    hold_boot_tail: bool,
) -> Result<()> {
    load_persisted_session_tail_with_card_check(
        connection,
        path,
        record,
        max_bytes,
        hold_boot_tail,
        None,
    )
    .map(|_| ())
}

fn load_persisted_session_tail_with_card_check(
    connection: &rusqlite::Connection,
    path: &FsPath,
    record: &mut PersistedSessionRecord,
    max_bytes: usize,
    hold_boot_tail: bool,
    indexed_session_cards: Option<&HashMap<&str, (&str, &TestRunCardRef)>>,
) -> Result<Vec<VerifiedColdTerminalCard>> {
    let total_message_count = usize::try_from(record.session.message_count)
        .context("persisted transcript count does not fit this platform")?;
    let mut start_index = total_message_count.saturating_sub(SQLITE_SESSION_TAIL_MESSAGES);
    let mut statement = connection
        .prepare(
            "SELECT position, message_id, value_json
             FROM messages
             WHERE session_id = ?1 AND position >= ?2 AND position < ?3
             ORDER BY position ASC",
        )
        .with_context(|| {
            format!(
                "failed to prepare persisted transcript tail for `{}`",
                record.session.id
            )
        })?;
    let rows = statement
        .query_map(
            rusqlite::params![
                record.session.id,
                i64::try_from(start_index)
                    .context("persisted transcript position exceeds SQLite integer range")?,
                i64::try_from(total_message_count)
                    .context("persisted transcript count exceeds SQLite integer range")?
            ],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .with_context(|| {
            format!(
                "failed to query persisted transcript tail for `{}`",
                record.session.id
            )
        })?;
    let mut messages = Vec::new();
    let mut unusable_tail: Option<String> = None;
    for (expected_position, row) in (start_index..total_message_count).zip(rows) {
        let (position, message_id, encoded) = row.with_context(|| {
            format!(
                "failed to read persisted transcript tail for `{}` from `{}`",
                record.session.id,
                path.display()
            )
        })?;
        let actual_position = usize::try_from(position)
            .context("persisted transcript position is negative or too large")?;
        if actual_position != expected_position {
            unusable_tail = Some(format!("gap at position {expected_position}"));
            break;
        }
        let message: Message = serde_json::from_str(&encoded).with_context(|| {
            format!(
                "failed to parse transcript position {actual_position} for `{}`",
                record.session.id
            )
        })?;
        if message.id() != message_id {
            bail!(
                "transcript position {actual_position} row id `{message_id}` does not match embedded id `{}` for `{}`",
                message.id(),
                record.session.id
            );
        }
        messages.push(message);
    }
    let expected_tail_len = total_message_count.saturating_sub(start_index);
    if unusable_tail.is_none() && messages.len() != expected_tail_len {
        unusable_tail = Some(format!(
            "expected {expected_tail_len} retained messages but loaded {}",
            messages.len()
        ));
    }
    // A REMOTE-PROXY transcript whose local rows do not cover the range
    // implied by `message_count` is a hydration state, not corruption: the
    // transcript lives on the remote host, so its metadata can legitimately
    // know a count while zero `messages` rows exist locally.
    //
    // A LOCAL session in the same shape must be quarantined instead: its
    // normalized SQLite rows are the transcript authority, not a cache that
    // remote hydration can replace. Return before mutating record so the
    // row-level loader quarantines the session and full persistence preserves
    // the damaged rows for deliberate recovery instead of overwriting them.
    if let Some(reason) = unusable_tail {
        let is_remote_proxy = validate_remote_proxy_identity(
            record.remote_id.as_deref(),
            record.remote_session_id.as_deref(),
        )?
        .is_some();
        if !is_remote_proxy {
            bail!(
                "local session `{}` transcript tail is inconsistent ({reason}); preserving its persisted row for recovery",
                record.session.id
            );
        }
        if !messages.is_empty() {
            // A partial tail means the rows themselves disagree with the
            // metadata, which is worth surfacing. Zero rows is the ordinary
            // unhydrated/proxy case and stays quiet to avoid boot-time noise
            // proportional to the number of proxy sessions.
            eprintln!(
                "persist> session `{}` transcript tail is inconsistent ({reason}); starting it unhydrated",
                record.session.id
            );
        }
        record.message_start_index = total_message_count;
        record.session.messages = MessageSequence::default();
        record.session.messages_loaded = total_message_count == 0;
        return Ok(Vec::new());
    }
    let is_remote_proxy = validate_remote_proxy_identity(
        record.remote_id.as_deref(),
        record.remote_session_id.as_deref(),
    )?
    .is_some();
    let mut verified_cold_terminal_cards = Vec::new();
    let needs_full_boot_tail = hold_boot_tail
        || is_remote_proxy
        || matches!(
            record.session.status,
            SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
        )
        || record.engram_unadmitted_active_turn.is_some()
        || record.queued_prompts.iter().any(|queued| {
            queued.promoted_message_index.is_none() && !queued.promotion_disposition_known
        });
    if !needs_full_boot_tail {
        let remove_count =
            prefix_eviction_count_for_budget(&messages, SQLITE_SESSION_TAIL_MESSAGES, max_bytes);
        if remove_count > 0 {
            // Preserve an unrepaired delegation bootstrap marker at position 0
            // (`start_index == 0`) through boot child-link repair so the
            // missing-delegation write safeguard cannot be bypassed by
            // byte-evicting the marker first.
            let mut hold_for_durable_card = start_index == 0
                && messages
                    .first()
                    .and_then(|message| {
                        delegation_id_from_message_marker(message, &record.session.id)
                    })
                    .is_some_and(|delegation_id| {
                        record.session.parent_delegation_id.as_deref()
                            != Some(delegation_id.as_str())
                    });
            let mut newly_evicted_terminal_cards = Vec::new();
            if !hold_for_durable_card
                && let Some(session_cards) = indexed_session_cards
            {
                for message in &messages[..remove_count] {
                    if let Some(&(run_id, card)) = session_cards.get(message.id()) {
                        let Message::TestRun { run, .. } = message else {
                            continue;
                        };
                        // Metadata `terminal=true` or `failure_detail_version`
                        // alone cannot authorize evicting a durable Running
                        // card (deferred transcript row) or a durable Failed
                        // card (whose excerpt is always re-verified on the
                        // first scan after restart). Only a durable `Passed`
                        // body is proven terminal with no excerpt obligation.
                        if run.state != TestRunState::Passed {
                            hold_for_durable_card = true;
                            newly_evicted_terminal_cards.clear();
                            break;
                        }
                        newly_evicted_terminal_cards.push(VerifiedColdTerminalCard {
                            run_id: run_id.to_owned(),
                            started_at: run.started_at.clone().or_else(|| card.started_at.clone()),
                            snapshot: Some(run.clone()),
                        });
                    }
                }
            }
            if !hold_for_durable_card {
                messages.drain(..remove_count);
                start_index = start_index.saturating_add(remove_count);
                verified_cold_terminal_cards.extend(newly_evicted_terminal_cards);
            }
        }
    }
    record.message_start_index = start_index;
    record.session.messages = messages.into();
    record.session.messages_loaded = start_index == 0;
    Ok(verified_cold_terminal_cards)
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_BOOT_SESSION_QUERIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static TEST_BOOT_CHECKPOINT_CELLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Sessions whose transcript tail a boot loaded on this thread, in order.
    pub(crate) static BOOT_TAIL_LOADS: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

pub(crate) fn persisted_message_position(
    path: &FsPath,
    session_id: &str,
    message_id: &str,
) -> Result<Option<usize>> {
    let connection = open_sqlite_state_read_connection(path)?;
    persisted_message_position_with_connection(&connection, session_id, message_id)
}

pub(crate) fn persisted_message_position_with_connection(
    connection: &rusqlite::Connection,
    session_id: &str,
    message_id: &str,
) -> Result<Option<usize>> {
    match connection.query_row(
        "SELECT position
         FROM messages
         WHERE session_id = ?1 AND message_id = ?2",
        rusqlite::params![session_id, message_id],
        |row| row.get::<_, i64>(0),
    ) {
        Ok(position) => Ok(Some(usize::try_from(position).context(
            "persisted transcript cursor position is negative or too large",
        )?)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(err) => Err(err).with_context(|| {
            format!("failed to resolve transcript cursor for session `{session_id}`")
        }),
    }
}

#[cfg(test)]
pub(crate) fn load_persisted_message_range(
    path: &FsPath,
    session_id: &str,
    start_index: usize,
    end_index: usize,
) -> Result<Vec<(usize, Message)>> {
    if start_index >= end_index {
        return Ok(Vec::new());
    }
    let connection = open_sqlite_state_read_connection(path)?;
    load_persisted_message_range_with_connection(&connection, session_id, start_index, end_index)
}

pub(crate) fn load_persisted_message_range_with_connection(
    connection: &rusqlite::Connection,
    session_id: &str,
    start_index: usize,
    end_index: usize,
) -> Result<Vec<(usize, Message)>> {
    if start_index >= end_index {
        return Ok(Vec::new());
    }
    let mut statement = connection
        .prepare(
            "SELECT position, message_id, value_json
             FROM messages
             WHERE session_id = ?1 AND position >= ?2 AND position < ?3
             ORDER BY position ASC",
        )
        .with_context(|| format!("failed to prepare transcript page for session `{session_id}`"))?;
    let rows = statement
        .query_map(
            rusqlite::params![
                session_id,
                i64::try_from(start_index)
                    .context("transcript page start exceeds SQLite integer range")?,
                i64::try_from(end_index)
                    .context("transcript page end exceeds SQLite integer range")?,
            ],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .with_context(|| format!("failed to query transcript page for session `{session_id}`"))?;
    let mut messages = Vec::new();
    for row in rows {
        let (position, message_id, encoded) = row.with_context(|| {
            format!("failed to read transcript page for session `{session_id}`")
        })?;
        let position = usize::try_from(position)
            .context("persisted transcript position is negative or too large")?;
        let message: Message = serde_json::from_str(&encoded).with_context(|| {
            format!("failed to parse transcript position {position} for session `{session_id}`")
        })?;
        if message.id() != message_id {
            bail!(
                "transcript position {position} row id `{message_id}` does not match embedded id `{}` for session `{session_id}`",
                message.id()
            );
        }
        messages.push((position, message));
    }
    Ok(messages)
}
