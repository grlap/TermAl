/*
Telegram relay
Telegram Bot API <-> TermAl project/session relay
Poll updates
  -> link chat / parse command / forward free text
  -> resolve an explicit or latest promptable project-root session
  -> optionally forward assistant replies from targeted sessions
  -> persist chat binding and forwarding cursors
The relay runs inside the main backend process from Settings -> Telegram. It
does not currently expose project digests or digest actions.
*/

use crate::delegations::MAX_DELEGATION_PROMPT_BYTES;
use crate::telegram_clients::{
    TelegramActionClient, TelegramCallbackQuery, TelegramCallbackResponder, TelegramChatMessage,
    TelegramMessageSender, TelegramPromptClient, TelegramUpdate,
};
use crate::telegram_digest::{
    TelegramIncomingCommand, edit_telegram_digest_message, parse_telegram_command_for_bot,
    parse_telegram_digest_callback_data, resolve_telegram_digest_callback_project,
    select_telegram_project, select_telegram_project_session, send_fresh_telegram_digest,
    send_fresh_telegram_digest_from_response, send_or_edit_telegram_digest_from_response,
    send_telegram_project_sessions, send_telegram_projects, telegram_action_error_text,
    telegram_callback_action_error_text, telegram_command_mentions_other_bot, telegram_help_text,
    telegram_prompt_error_text,
};
use crate::telegram_forwarding::{
    apply_assistant_forwarding_plan, ensure_selected_session_forwarding_baseline,
    forward_relevant_assistant_messages, prepare_assistant_forwarding_for_telegram_prompt,
    resolve_telegram_project_prompt_session,
};
use crate::telegram_runtime::TelegramBotConfig;
use crate::telegram_state::{
    TelegramBotState, effective_telegram_chat_id, log_telegram_error,
    resolve_telegram_active_project_id, telegram_active_project_id,
};
use crate::wire_project_digest::ProjectActionId;
use anyhow::Result;
use std::time::Duration;

/// Handles Telegram update.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TelegramUpdateHandlingOutcome {
    pub(crate) dirty: bool,
    pub(crate) final_sync_satisfied: bool,
}

impl TelegramUpdateHandlingOutcome {
    fn unsynced(dirty: bool) -> Self {
        Self {
            dirty,
            final_sync_satisfied: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TelegramPromptForwardOutcome {
    pub(crate) dirty: bool,
    pub(crate) final_sync_satisfied: bool,
}

pub(crate) const TELEGRAM_CHAT_WORK_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);
pub(crate) const TELEGRAM_CHAT_WORK_RATE_LIMIT_MAX: usize = 20;
pub(crate) const TELEGRAM_CHAT_WORK_RATE_LIMIT_TEXT: &str =
    "Telegram actions are rate-limited. Try again in a moment.";

pub(crate) fn telegram_prompt_exceeds_byte_limit(text: &str) -> bool {
    text.len() > MAX_DELEGATION_PROMPT_BYTES
}

pub(crate) fn telegram_chat_work_is_rate_limited(
    state: &mut TelegramBotState,
    chat_id: i64,
) -> bool {
    telegram_chat_work_is_rate_limited_at(state, chat_id, std::time::Instant::now())
}

pub(crate) fn telegram_chat_work_is_rate_limited_at(
    state: &mut TelegramBotState,
    chat_id: i64,
    now: std::time::Instant,
) -> bool {
    prune_expired_telegram_chat_work_rate_limits(state, now);
    let entries = state.chat_work_rate_limit.entry(chat_id).or_default();
    if entries.len() >= TELEGRAM_CHAT_WORK_RATE_LIMIT_MAX {
        return true;
    }
    entries.push_back(now);
    false
}

fn prune_expired_telegram_chat_work_rate_limits(
    state: &mut TelegramBotState,
    now: std::time::Instant,
) {
    // Scan every chat bucket on each limiter touch so idle chats do not keep
    // expired timestamps forever. Buckets with no fresh entries are dropped.
    state.chat_work_rate_limit.retain(|_, entries| {
        while entries
            .front()
            .is_some_and(|entry| now.duration_since(*entry) >= TELEGRAM_CHAT_WORK_RATE_LIMIT_WINDOW)
        {
            entries.pop_front();
        }
        !entries.is_empty()
    });
}

pub(crate) fn handle_telegram_update(
    telegram: &impl TelegramCallbackResponder,
    termal: &(impl TelegramPromptClient + TelegramActionClient),
    config: &TelegramBotConfig,
    state: &mut TelegramBotState,
    update: TelegramUpdate,
) -> Result<TelegramUpdateHandlingOutcome> {
    if let Some(callback_query) = update.callback_query {
        return handle_telegram_callback_query(telegram, termal, config, state, callback_query)
            .map(TelegramUpdateHandlingOutcome::unsynced);
    }
    if let Some(message) = update.message {
        return handle_telegram_message_for_relay(telegram, termal, config, state, message);
    }
    Ok(TelegramUpdateHandlingOutcome::default())
}

/// Handles Telegram message.
#[cfg(test)]
pub(crate) fn handle_telegram_message(
    telegram: &impl TelegramMessageSender,
    termal: &(impl TelegramPromptClient + TelegramActionClient),
    config: &TelegramBotConfig,
    state: &mut TelegramBotState,
    message: TelegramChatMessage,
) -> Result<bool> {
    Ok(handle_telegram_message_for_relay(telegram, termal, config, state, message)?.dirty)
}

fn handle_telegram_message_for_relay(
    telegram: &impl TelegramMessageSender,
    termal: &(impl TelegramPromptClient + TelegramActionClient),
    config: &TelegramBotConfig,
    state: &mut TelegramBotState,
    message: TelegramChatMessage,
) -> Result<TelegramUpdateHandlingOutcome> {
    let Some(text) = message
        .text
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    else {
        return Ok(TelegramUpdateHandlingOutcome::default());
    };
    let chat_id = message.chat.id;

    if effective_telegram_chat_id(config, state).is_none() {
        if telegram_command_mentions_other_bot(text, config.bot_username.as_deref()) {
            return Ok(TelegramUpdateHandlingOutcome::default());
        }
        if matches!(
            parse_telegram_command_for_bot(text, config.bot_username.as_deref())
                .map(|command| command.command),
            Some(TelegramIncomingCommand::Start | TelegramIncomingCommand::Help)
        ) {
            state.chat_id = Some(chat_id);
            telegram.send_message(chat_id, &telegram_help_text(config, state), None)?;
            return Ok(TelegramUpdateHandlingOutcome::unsynced(true));
        }
        return Ok(TelegramUpdateHandlingOutcome::default());
    }

    if effective_telegram_chat_id(config, state) != Some(chat_id) {
        return Ok(TelegramUpdateHandlingOutcome::default());
    }

    if text.starts_with('/') {
        if telegram_command_mentions_other_bot(text, config.bot_username.as_deref()) {
            return Ok(TelegramUpdateHandlingOutcome::default());
        }
        let Some(command) = parse_telegram_command_for_bot(text, config.bot_username.as_deref())
        else {
            if telegram_chat_work_is_rate_limited(state, chat_id) {
                telegram.send_message(chat_id, TELEGRAM_CHAT_WORK_RATE_LIMIT_TEXT, None)?;
                return Ok(TelegramUpdateHandlingOutcome::default());
            }
            telegram.send_message(chat_id, &telegram_help_text(config, state), None)?;
            return Ok(TelegramUpdateHandlingOutcome::default());
        };
        if telegram_chat_work_is_rate_limited(state, chat_id) {
            telegram.send_message(chat_id, TELEGRAM_CHAT_WORK_RATE_LIMIT_TEXT, None)?;
            return Ok(TelegramUpdateHandlingOutcome::default());
        }

        return match command.command {
            TelegramIncomingCommand::Start | TelegramIncomingCommand::Help => {
                telegram.send_message(chat_id, &telegram_help_text(config, state), None)?;
                Ok(TelegramUpdateHandlingOutcome::default())
            }
            TelegramIncomingCommand::Status => {
                if config.project_digests_enabled {
                    send_fresh_telegram_digest(telegram, termal, config, state, chat_id)
                        .map(TelegramUpdateHandlingOutcome::unsynced)
                } else {
                    telegram.send_message(
                        chat_id,
                        "Project digests are temporarily disabled. Use /sessions and /session to choose a target.",
                        None,
                    )?;
                    Ok(TelegramUpdateHandlingOutcome::default())
                }
            }
            TelegramIncomingCommand::Projects => {
                send_telegram_projects(telegram, termal, config, state, chat_id)
                    .map(TelegramUpdateHandlingOutcome::unsynced)
            }
            TelegramIncomingCommand::Project => {
                select_telegram_project(telegram, termal, config, state, chat_id, command.args)
                    .map(TelegramUpdateHandlingOutcome::unsynced)
            }
            TelegramIncomingCommand::Sessions => {
                send_telegram_project_sessions(telegram, termal, config, state, chat_id)
                    .map(TelegramUpdateHandlingOutcome::unsynced)
            }
            TelegramIncomingCommand::Session => select_telegram_project_session(
                telegram,
                termal,
                config,
                state,
                chat_id,
                command.args,
            )
            .map(TelegramUpdateHandlingOutcome::unsynced),
            TelegramIncomingCommand::Action(action_id) => {
                if config.project_digests_enabled {
                    let (project_id, mut dirty) = resolve_telegram_active_project_id(config, state);
                    match termal.dispatch_project_action(&project_id, action_id.as_str()) {
                        Ok(digest) => {
                            dirty |= send_fresh_telegram_digest_from_response(
                                telegram, config, state, chat_id, &digest,
                            )?;
                            Ok(TelegramUpdateHandlingOutcome::unsynced(dirty))
                        }
                        Err(err) => {
                            log_telegram_error("failed to dispatch Telegram action", &err);
                            telegram.send_message(
                                chat_id,
                                &telegram_action_error_text(action_id, &err),
                                None,
                            )?;
                            Ok(TelegramUpdateHandlingOutcome::unsynced(dirty))
                        }
                    }
                } else {
                    telegram.send_message(
                        chat_id,
                        "Project digest actions are temporarily disabled. Send free text to the selected session instead.",
                        None,
                    )?;
                    Ok(TelegramUpdateHandlingOutcome::default())
                }
            }
        };
    }

    // Oversized free-text prompts are rejected before consuming chat work quota:
    // they never reach backend work, and the user may need quota to send a
    // smaller correction immediately after the warning.
    if telegram_prompt_exceeds_byte_limit(text) {
        telegram.send_message(
            chat_id,
            &format!(
                "That prompt is too large for TermAl. Keep Telegram prompts at or below {} bytes.",
                MAX_DELEGATION_PROMPT_BYTES
            ),
            None,
        )?;
        return Ok(TelegramUpdateHandlingOutcome::default());
    }
    if telegram_chat_work_is_rate_limited(state, chat_id) {
        telegram.send_message(chat_id, TELEGRAM_CHAT_WORK_RATE_LIMIT_TEXT, None)?;
        return Ok(TelegramUpdateHandlingOutcome::default());
    }

    match forward_telegram_text_to_project_for_relay(telegram, termal, config, state, chat_id, text)
    {
        Ok(outcome) => Ok(TelegramUpdateHandlingOutcome {
            dirty: outcome.dirty,
            final_sync_satisfied: outcome.final_sync_satisfied,
        }),
        Err(err) => {
            log_telegram_error("failed to forward Telegram prompt", &err);
            telegram.send_message(chat_id, &telegram_prompt_error_text(&err), None)?;
            Ok(TelegramUpdateHandlingOutcome::default())
        }
    }
}

/// Handles Telegram callback query.
pub(crate) fn handle_telegram_callback_query(
    telegram: &impl TelegramCallbackResponder,
    termal: &impl TelegramActionClient,
    config: &TelegramBotConfig,
    state: &mut TelegramBotState,
    callback_query: TelegramCallbackQuery,
) -> Result<bool> {
    let Some(message) = callback_query.message else {
        return Ok(false);
    };
    let chat_id = message.chat.id;
    if effective_telegram_chat_id(config, state) != Some(chat_id) {
        let _ = telegram.answer_callback_query(&callback_query.id, "This chat is not linked.");
        return Ok(false);
    }

    if !config.project_digests_enabled {
        let _ = telegram.answer_callback_query(
            &callback_query.id,
            "Project digest controls are temporarily disabled.",
        );
        return Ok(false);
    }

    let Some(raw_callback_data) = callback_query
        .data
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        let _ = telegram.answer_callback_query(&callback_query.id, "That action is empty.");
        return Ok(false);
    };
    let Some((project_token, raw_action_id)) =
        parse_telegram_digest_callback_data(raw_callback_data)
    else {
        let text = if ProjectActionId::parse(raw_callback_data).is_ok() {
            "That action is from an older digest. Send /status to refresh."
        } else {
            "Unknown action."
        };
        let _ = telegram.answer_callback_query(&callback_query.id, text);
        return Ok(false);
    };
    let Some(project_id) = resolve_telegram_digest_callback_project(config, &project_token) else {
        let _ = telegram.answer_callback_query(
            &callback_query.id,
            "That project is no longer available to this relay.",
        );
        return Ok(false);
    };
    let action_id = match ProjectActionId::parse(&raw_action_id) {
        Ok(action_id) => action_id,
        Err(_) => {
            let _ = telegram.answer_callback_query(&callback_query.id, "Unknown action.");
            return Ok(false);
        }
    };
    if telegram_chat_work_is_rate_limited(state, chat_id) {
        let _ =
            telegram.answer_callback_query(&callback_query.id, TELEGRAM_CHAT_WORK_RATE_LIMIT_TEXT);
        return Ok(false);
    }
    let mut dirty = false;
    let digest = match termal.dispatch_project_action(&project_id, action_id.as_str()) {
        Ok(digest) => digest,
        Err(err) => {
            log_telegram_error("failed to dispatch Telegram callback action", &err);
            // Telegram requires callback queries to be answered promptly. Send
            // the toast first, then try the longer chat explanation; if the
            // chat send fails, the caller should still log that delivery error.
            let _ = telegram.answer_callback_query(
                &callback_query.id,
                &telegram_callback_action_error_text(action_id, &err),
            );
            telegram.send_message(chat_id, &telegram_action_error_text(action_id, &err), None)?;
            return Ok(dirty);
        }
    };
    let _ = telegram.answer_callback_query(&callback_query.id, action_id.label());
    if project_id == telegram_active_project_id(config, state) {
        dirty |= send_or_edit_telegram_digest_from_response(
            telegram,
            config,
            state,
            chat_id,
            Some(message.message_id),
            &digest,
        )?;
    } else {
        edit_telegram_digest_message(telegram, config, chat_id, message.message_id, &digest)?;
    }
    Ok(dirty)
}

/// Handles forward Telegram text to project.
#[cfg(test)]
pub(crate) fn forward_telegram_text_to_project(
    telegram: &impl TelegramMessageSender,
    termal: &impl TelegramPromptClient,
    config: &TelegramBotConfig,
    state: &mut TelegramBotState,
    chat_id: i64,
    text: &str,
) -> Result<bool> {
    Ok(
        forward_telegram_text_to_project_for_relay(telegram, termal, config, state, chat_id, text)?
            .dirty,
    )
}

pub(crate) fn forward_telegram_text_to_project_for_relay(
    telegram: &impl TelegramMessageSender,
    termal: &impl TelegramPromptClient,
    config: &TelegramBotConfig,
    state: &mut TelegramBotState,
    chat_id: i64,
    text: &str,
) -> Result<TelegramPromptForwardOutcome> {
    let (project_id, mut dirty) = resolve_telegram_active_project_id(config, state);
    let digest_primary_session_id = if config.project_digests_enabled {
        termal.get_project_digest(&project_id)?.primary_session_id
    } else {
        None
    };
    let (session_id, session_target_dirty) = resolve_telegram_project_prompt_session(
        termal,
        &project_id,
        state,
        digest_primary_session_id.as_deref(),
        true,
    )?;
    dirty |= session_target_dirty;
    if config.forward_assistant_replies
        && let Some(session_id) = state.selected_session_id.clone()
    {
        match ensure_selected_session_forwarding_baseline(termal, state, &session_id) {
            Ok(changed) => dirty |= changed,
            Err(err) => log_telegram_error("failed to baseline selected Telegram session", &err),
        }
    }
    let Some(session_id) = session_id.as_deref() else {
        telegram.send_message(
            chat_id,
            "No active project session is available yet. Start one in TermAl first.",
            None,
        )?;
        return Ok(TelegramPromptForwardOutcome {
            dirty,
            final_sync_satisfied: false,
        });
    };

    let pre_send_assistant_forwarding_plan = if config.forward_assistant_replies {
        Some(prepare_assistant_forwarding_for_telegram_prompt(
            termal, session_id,
        )?)
    } else {
        None
    };
    termal.send_session_message(session_id, text)?;
    if let Some(plan) = pre_send_assistant_forwarding_plan {
        dirty |= apply_assistant_forwarding_plan(state, plan);
    }
    if config.project_digests_enabled {
        let next_digest = match termal.get_project_digest(&project_id) {
            Ok(digest) => digest,
            Err(err) => {
                log_telegram_error("failed to refresh digest after Telegram prompt", &err);
                return Ok(TelegramPromptForwardOutcome {
                    dirty,
                    final_sync_satisfied: false,
                });
            }
        };
        match send_fresh_telegram_digest_from_response(
            telegram,
            config,
            state,
            chat_id,
            &next_digest,
        ) {
            Ok(changed) => dirty |= changed,
            Err(err) => {
                log_telegram_error("failed to send digest after Telegram prompt", &err);
                return Ok(TelegramPromptForwardOutcome {
                    dirty,
                    final_sync_satisfied: false,
                });
            }
        }
    }
    // The agent's reply usually has not landed yet. The regular relay poll
    // checks only this armed session afterwards; it no longer builds a project
    // digest to discover a forwarding target.
    if config.forward_assistant_replies {
        dirty |=
            forward_relevant_assistant_messages(telegram, termal, state, chat_id, Some(session_id));
    }
    Ok(TelegramPromptForwardOutcome {
        dirty,
        final_sync_satisfied: true,
    })
}
