// The Telegram relay: the Telegram Bot API <-> TermAl project/session relay
// that runs inside the backend process, and the HTTP surface around it.
//
// One child per responsibility:
// - updates: update, callback and prompt handling; its header describes the
//   relay's flow;
// - runtime: relay lifecycle, supervision and configuration;
// - state: the persisted relay state and log redaction;
// - clients: the Telegram and TermAl HTTP clients and the narrow wire
//   projections they read;
// - messages: send-message chunking;
// - forwarding: the assistant-message forwarding state machine;
// - digest: digest rendering, project and session selection, command
//   parsing and user-facing error text;
// - settings: the settings HTTP surface (config, status, test);
// - documents: the route that sends one Markdown file of a session to the
//   linked chat.
//
// The nine are private. This module re-exports by name what production code
// in the rest of termal takes from them and, under cfg(test), the nine
// whole.
//
// The children were modules of src/: telegram.rs (now updates), the files
// telegram_*.rs and the directory telegram_documents/.

mod clients;
mod digest;
mod documents;
mod forwarding;
mod messages;
mod runtime;
mod settings;
mod state;
mod updates;

pub(crate) use self::documents::send_session_telegram_document;
pub(crate) use self::runtime::TelegramRelayRuntime;
pub(crate) use self::settings::{
    get_telegram_status, test_telegram_connection, update_telegram_config,
};

#[cfg(test)]
pub(crate) use self::{
    clients::*, digest::*, documents::*, forwarding::*, messages::*, runtime::*, settings::*,
    state::*, updates::*,
};
