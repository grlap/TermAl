/*
 * TermAl coordination CLI: `termal sessions ...` and `termal mailbox ...`.
 *
 * Owns: argument parsing for the coordination subcommands, the explicit caller
 * identity (`--as-session`) with its root-session guard, exit-code
 * classification, and the human-readable / `--json` rendering of results.
 *
 * Deliberately does not own: any HTTP, session-name resolution, idempotency,
 * safe-replay, FIFO or CAS-acknowledgement semantics. Every operation runs
 * through `TermalDelegationMcpBridge` in `src/delegation_mcp/` (the code
 * path behind the `termal_*` MCP tools), so the CLI is a thin client of the
 * loopback HTTP API, inherits the MCP contracts verbatim, and never opens the
 * live SQLite database.
 *
 * Provenance: new module for the MCP-less coordination fallback; nothing was
 * moved here from another file.
 */

use crate::coordination::instructions::{
    TERMAL_MAILBOX_COVERAGE_GUIDANCE, TERMAL_MAILBOX_GUIDANCE, TERMAL_MAILBOX_WAKE_GUIDANCE,
};
use crate::delegation_mcp::{
    CallerClassificationFailure, TERMAL_SESSION_ID_ENV, TermalDelegationMcpBridge,
    default_termal_http_base_url, normalize_termal_http_base_url,
};
use crate::mailbox_test_request::{MailboxTestRequest, validate_mailbox_test_request};
use crate::mailboxes::{
    MAX_MAILBOX_BODY_BYTES, MailboxAppendReceipt, MailboxMessage, MailboxReadResponse,
    MailboxSummary,
};
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;

const COORDINATION_CLI_USAGE: &str = "usage:
  termal federation status [--as-session <id>] [--json] [--base-url <url>]
  termal sessions list [--as-session <id>] [--json] [--base-url <url>]
  termal sessions resume-paused [--dry-run] [--json] [--base-url <url>]
  termal mailbox list [--as-session <id>] [--json] [--base-url <url>]
  termal mailbox send [--as-session <id>] --to <session-id-or-name>
                      (--message <text> | --message-file <path or ->)
                      --idempotency-key <key> [--topic <text>]
                      [--state-stamp <text>] [--class <class>]
                      [--test-request-json <JSON>]
                      [--json] [--base-url <url>]
  termal mailbox read [--as-session <id>] --mailbox-id <id>
                      [--after <sequence>] [--limit <count>]
                      [--json] [--base-url <url>]
  termal mailbox read-message [--as-session <id>] --message-id <id>
                      [--json] [--base-url <url>]
  termal mailbox acknowledge [--as-session <id>] --mailbox-id <id>
                      --receipt <receipt> [--no-continuation]
                      [--json] [--base-url <url>]
  Legacy acknowledge accepts --expected <cursor> --through <last> instead
  of --receipt; every newly acknowledged visible message must have been issued.
  ACK alone never suppresses a wake. For standalone local mailboxes, a
  same-later-turn read and receipt ACK through its boundary can cover it when
  nothing is unread. --no-continuation declares that no later-turn work is owed
  for that local receipt's mailbox boundary. Use it only after processing all
  bodies and sending required replies. Later messages re-arm the wake. Numeric
  ACK cannot carry this declaration.
  For native relay and central-domain mailboxes, ACK the unchanged receipt
  without --no-continuation and keep the owed continuation.

Flags accept `--flag value` and `--flag=value`. `--as-session` is the root
session the command acts as and defaults to TERMAL_SESSION_ID; delegation-child
sessions are rejected exactly as they are for the peer MCP tools. `--base-url`
defaults to TERMAL_BASE_URL, then http://127.0.0.1:<TERMAL_PORT or 8787>.
Send receipts include senderProcessedThrough and senderCursorAdvanced. A fresh
send advances the sender cursor over its own message only when the cursor sat
immediately before it; unread inbound messages are never skipped. A duplicate
returns the current cursor snapshot and senderCursorAdvanced=false.
Read without --after starts after the caller's durable processedThrough;
--after 0 explicitly replays history. Read output includes afterSequence (the
boundary used), processedThrough (the cursor snapshot), receipt, hasMore and
nextAfterSequence. Reading never acknowledges. After processing a whole page,
acknowledge its unchanged --receipt, even after sending. Retry that receipt on
uncertainty; acknowledge pages in order. Old numeric clients must re-read if
issuance is missing (including unacknowledged pre-upgrade reads).
Domain receiptPending pages have no ACK authority until receipt issuance finishes;
repeat the identical read to resolve the bridge-owned key. readKeyExpired requires
a fresh logical read after expiry or a central restart.
A fresh receipt ACK advances the cursor past contiguous own sends appended
immediately after that page without skipping unread inbound mail; if inbound
mail arrived before your reply or more remains, read from the durable cursor.
Numeric ACK through an unissued reply still returns 409. Reads through an old MCP bridge that omits
issueReceipt are previews; upgrade/restart that bridge or use the current CLI.
Exit codes: 0 success; 2 usage or argument error (no request was sent);
1 any failure after a request was attempted (details on stderr).";

pub(crate) fn coordination_cli_usage() -> String {
    format!(
        "TermAl commands:
  termal [server]                         Start the HTTP server (default).
  termal repl [--agent] <agent>            Run an interactive REPL (alias: cli).
  termal [--agent] <agent>                REPL shortcut.
    Agents: codex, cursor, gemini, opencode, kimi.
    Claude sessions run through the server UI, not the REPL.
  termal delegation-mcp --parent-session-id <id> [--base-url <url>] [--compact-tools]
                                         Run the parent-scoped stdio MCP bridge.
  termal --help | -h | help               Print help without starting the host.
    Help is also available after a subcommand.

sessions list lists root sessions. The MCP delegation spawn tool creates
children, not roots; it is not a CLI subcommand. Create roots through the
server UI or POST /api/sessions (docs/architecture.md).

sessions resume-paused resumes every paused root session queue on this host,
except queues an operator paused by Stop, through each session's own Resume.
--dry-run lists each paused session, its pause reason and what the action
would do, and resumes nothing. It is the operator's action: an agent runs it
without --dry-run only when the operator asks.

{COORDINATION_CLI_USAGE}\n\n{TERMAL_MAILBOX_GUIDANCE}\n{TERMAL_MAILBOX_COVERAGE_GUIDANCE}\n{TERMAL_MAILBOX_WAKE_GUIDANCE}"
    )
}

/// `termal sessions list` needs no caller identity: the inventory tool only
/// reads `/api/state` and never transmits the serving session id. The bridge
/// still requires a syntactically valid id, so this placeholder stands in when
/// `--as-session` is omitted.
const COORDINATION_CLI_INVENTORY_CALLER_ID: &str = "session-coordination-cli";

/// An argument problem detected before any request was sent. `main` maps it to
/// exit code 2 so scripts can tell "fix the invocation" from "the server or
/// the request failed" (exit code 1).
#[derive(Debug)]
struct CoordinationCliUsageError(String);

impl std::fmt::Display for CoordinationCliUsageError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}\n\n{}", self.0, coordination_cli_usage())
    }
}

impl std::error::Error for CoordinationCliUsageError {}

fn coordination_cli_usage_error(message: impl Into<String>) -> anyhow::Error {
    CoordinationCliUsageError(message.into()).into()
}

/// Process exit code for a top-level failure: usage errors are 2, everything
/// else (transport, backend rejection, unexpected response shape) is 1.
pub(crate) fn coordination_cli_exit_code(err: &anyhow::Error) -> i32 {
    if err.downcast_ref::<CoordinationCliUsageError>().is_some() {
        2
    } else {
        1
    }
}

/// Where the body of a `mailbox send` comes from. Resolved only after parsing
/// succeeds, so a bad file path is still a usage error and sends nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CoordinationCliMessageSource {
    Inline(String),
    File(PathBuf),
    Stdin,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CoordinationCliCommand {
    Help,
    MailboxTestSend {
        ordinary: Box<CoordinationCliCommand>,
        test_request: MailboxTestRequest,
    },
    FederationStatus {
        as_session: String,
    },
    SessionsList {
        as_session: Option<String>,
    },
    SessionsResumePaused {
        dry_run: bool,
    },
    MailboxList {
        as_session: String,
    },
    MailboxSend {
        as_session: String,
        to: String,
        message: CoordinationCliMessageSource,
        idempotency_key: String,
        topic: Option<String>,
        state_stamp: Option<String>,
        class: Option<String>,
    },
    MailboxRead {
        as_session: String,
        mailbox_id: String,
        after_sequence: Option<u64>,
        limit: Option<u64>,
    },
    MailboxReadMessage {
        as_session: String,
        message_id: String,
    },
    MailboxAcknowledge {
        as_session: String,
        mailbox_id: String,
        expected_processed_through: u64,
        processed_through: u64,
    },
    MailboxAcknowledgeReceipt {
        as_session: String,
        mailbox_id: String,
        receipt: String,
        no_continuation: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CoordinationCliInvocation {
    pub(crate) command: CoordinationCliCommand,
    pub(crate) json: bool,
    pub(crate) base_url: Option<String>,
}

/// Named flag values collected before the command is known, so every command
/// shares one grammar (`--flag value`, `--flag=value`, duplicates rejected)
/// and reports leftovers it does not understand.
#[derive(Default)]
struct CoordinationCliFlags {
    values: BTreeMap<String, String>,
}

impl CoordinationCliFlags {
    fn insert(&mut self, name: &str, value: String) -> Result<()> {
        if self.values.insert(name.to_owned(), value).is_some() {
            return Err(coordination_cli_usage_error(format!(
                "`{name}` was given more than once"
            )));
        }
        Ok(())
    }

    /// Identifier-like values are trimmed, matching what the bridge does with
    /// the same fields; message text is taken raw elsewhere.
    fn take_optional(&mut self, name: &str) -> Option<String> {
        self.values
            .remove(name)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    }

    fn take_required(&mut self, name: &str) -> Result<String> {
        self.take_optional(name)
            .ok_or_else(|| coordination_cli_usage_error(format!("`{name}` is required")))
    }

    fn take_optional_u64(&mut self, name: &str) -> Result<Option<u64>> {
        self.take_optional(name)
            .map(|value| {
                value.trim().parse::<u64>().map_err(|_| {
                    coordination_cli_usage_error(format!(
                        "`{name}` must be a non-negative integer, got `{value}`"
                    ))
                })
            })
            .transpose()
    }

    fn take_required_u64(&mut self, name: &str) -> Result<u64> {
        self.take_optional_u64(name)?
            .ok_or_else(|| coordination_cli_usage_error(format!("`{name}` is required")))
    }

    fn finish(self, command: &str) -> Result<()> {
        if self.values.is_empty() {
            return Ok(());
        }
        let unexpected = self.values.keys().cloned().collect::<Vec<_>>().join(", ");
        Err(coordination_cli_usage_error(format!(
            "`{command}` does not accept {unexpected}"
        )))
    }
}

/// Tokens the parser treats as options rather than values: long flags and
/// the recognized short help alias.
fn is_coordination_cli_option_token(argument: &str) -> bool {
    argument.starts_with("--") || argument == "-h"
}

/// Splits `--name=value` into its parts; every other argument is returned
/// unchanged with no inline value.
fn split_coordination_cli_flag(argument: &str) -> (String, Option<String>) {
    if argument.starts_with("--") {
        if let Some((name, value)) = argument.split_once('=') {
            return (name.to_owned(), Some(value.to_owned()));
        }
    }
    (argument.to_owned(), None)
}

pub(crate) fn coordination_cli_help() -> CoordinationCliInvocation {
    CoordinationCliInvocation {
        command: CoordinationCliCommand::Help,
        json: false,
        base_url: None,
    }
}

pub(crate) fn is_cli_help_argument(argument: &str) -> bool {
    matches!(argument, "--help" | "-h" | "help")
}

fn default_termal_session_id() -> Option<String> {
    std::env::var(TERMAL_SESSION_ID_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn take_optional_coordination_cli_session_id(
    flags: &mut CoordinationCliFlags,
    default_session_id: Option<&str>,
) -> Result<Option<String>> {
    match flags.values.remove("--as-session") {
        Some(value) => {
            let value = value.trim();
            if value.is_empty() {
                Err(coordination_cli_usage_error("`--as-session` is empty"))
            } else {
                Ok(Some(value.to_owned()))
            }
        }
        None => Ok(default_session_id.map(str::to_owned)),
    }
}

fn take_coordination_cli_session_id(
    flags: &mut CoordinationCliFlags,
    default_session_id: Option<&str>,
) -> Result<String> {
    take_optional_coordination_cli_session_id(flags, default_session_id)?.ok_or_else(|| {
        coordination_cli_usage_error(
            "`--as-session` is required when TERMAL_SESSION_ID is unavailable",
        )
    })
}

/// Parses `sessions ...` / `mailbox ...` arguments (the group word included).
/// Every rejection is a `CoordinationCliUsageError`; nothing here performs I/O.
pub(crate) fn parse_coordination_cli_args(
    args: impl IntoIterator<Item = String>,
) -> Result<CoordinationCliInvocation> {
    parse_coordination_cli_args_with_default_session_id(args, default_termal_session_id())
}

pub(crate) fn parse_coordination_cli_args_with_default_session_id(
    args: impl IntoIterator<Item = String>,
    default_session_id: Option<String>,
) -> Result<CoordinationCliInvocation> {
    let mut args = args.into_iter();
    let group = args.next().unwrap_or_default();
    let verb = args.next().unwrap_or_default();
    if is_cli_help_argument(&verb) {
        return Ok(coordination_cli_help());
    }
    let mut flags = CoordinationCliFlags::default();
    let mut json = false;
    let mut base_url: Option<String> = None;
    while let Some(argument) = args.next() {
        if is_cli_help_argument(&argument) {
            return Ok(coordination_cli_help());
        }
        let (name, inline_value) = split_coordination_cli_flag(&argument);
        if !name.starts_with("--") {
            return Err(coordination_cli_usage_error(format!(
                "unexpected argument `{argument}`"
            )));
        }
        if name == "--json" {
            if inline_value.is_some() {
                return Err(coordination_cli_usage_error("`--json` takes no value"));
            }
            if json {
                return Err(coordination_cli_usage_error(
                    "`--json` was given more than once",
                ));
            }
            json = true;
            continue;
        }
        if name == "--no-continuation" || name == "--dry-run" {
            if inline_value.is_some() {
                return Err(coordination_cli_usage_error(format!(
                    "`{name}` takes no value"
                )));
            }
            flags.insert(&name, "true".to_owned())?;
            continue;
        }
        // A following option token is never a value: `--as-session --json`
        // must fail here instead of sending `--json` as a session id, and a
        // help request anywhere still wins. Values that genuinely look like
        // options use the `--flag=value` form.
        let value = match inline_value {
            Some(value) => value,
            None => match args.next() {
                Some(help) if matches!(help.as_str(), "--help" | "-h") => {
                    return Ok(coordination_cli_help());
                }
                Some(value) if !is_coordination_cli_option_token(&value) => value,
                Some(option) => {
                    return Err(coordination_cli_usage_error(format!(
                        "`{name}` requires a value, but the next argument is the option \
                         `{option}`; use `{name}=<value>` for values that look like options"
                    )));
                }
                None => {
                    return Err(coordination_cli_usage_error(format!(
                        "`{name}` requires a value"
                    )));
                }
            },
        };
        if name == "--base-url" {
            if base_url.replace(value).is_some() {
                return Err(coordination_cli_usage_error(
                    "`--base-url` was given more than once",
                ));
            }
            continue;
        }
        flags.insert(&name, value)?;
    }

    let command_label = format!("{group} {verb}");
    let command = match (group.as_str(), verb.as_str()) {
        ("federation", "status") => CoordinationCliCommand::FederationStatus {
            as_session: take_coordination_cli_session_id(
                &mut flags,
                default_session_id.as_deref(),
            )?,
        },
        ("sessions", "resume-paused") => CoordinationCliCommand::SessionsResumePaused {
            dry_run: flags.values.remove("--dry-run").is_some(),
        },
        ("sessions", "list") => CoordinationCliCommand::SessionsList {
            as_session: take_optional_coordination_cli_session_id(
                &mut flags,
                default_session_id.as_deref(),
            )?,
        },
        ("mailbox", "list") => CoordinationCliCommand::MailboxList {
            as_session: take_coordination_cli_session_id(
                &mut flags,
                default_session_id.as_deref(),
            )?,
        },
        ("mailbox", "send") => {
            let as_session =
                take_coordination_cli_session_id(&mut flags, default_session_id.as_deref())?;
            let to = flags.take_required("--to")?;
            let inline = flags.values.remove("--message");
            let file = flags.take_optional("--message-file");
            let message = match (inline, file) {
                (Some(_), Some(_)) => {
                    return Err(coordination_cli_usage_error(
                        "pass either `--message` or `--message-file`, not both",
                    ));
                }
                (None, None) => {
                    return Err(coordination_cli_usage_error(
                        "`--message <text>` or `--message-file <path or ->` is required",
                    ));
                }
                (Some(text), None) => {
                    if text.trim().is_empty() {
                        return Err(coordination_cli_usage_error("`--message` is empty"));
                    }
                    CoordinationCliMessageSource::Inline(text)
                }
                (None, Some(path)) if path.trim() == "-" => CoordinationCliMessageSource::Stdin,
                (None, Some(path)) => CoordinationCliMessageSource::File(PathBuf::from(path)),
            };
            let class = flags.take_optional("--class");
            if let Some(class) = &class {
                // The mailbox schema admits exactly one class today; reject
                // anything else here instead of after a round trip.
                if class != "routine" {
                    return Err(coordination_cli_usage_error(format!(
                        "`--class` must be `routine`, got `{class}`"
                    )));
                }
            }
            let test_request = flags
                .values
                .remove("--test-request-json")
                .map(|value| {
                    let request: MailboxTestRequest =
                        serde_json::from_str(&value).map_err(|err| {
                            coordination_cli_usage_error(format!(
                                "invalid --test-request-json: {err}"
                            ))
                        })?;
                    validate_mailbox_test_request(&request)
                        .map_err(|err| coordination_cli_usage_error(err.message))?;
                    Ok::<_, anyhow::Error>(request)
                })
                .transpose()?;
            let ordinary = CoordinationCliCommand::MailboxSend {
                as_session,
                to,
                message,
                idempotency_key: flags.take_required("--idempotency-key")?,
                topic: flags.take_optional("--topic"),
                state_stamp: flags.take_optional("--state-stamp"),
                class,
            };
            match test_request {
                Some(test_request) => CoordinationCliCommand::MailboxTestSend {
                    ordinary: Box::new(ordinary),
                    test_request,
                },
                None => ordinary,
            }
        }
        ("mailbox", "read") => CoordinationCliCommand::MailboxRead {
            as_session: take_coordination_cli_session_id(
                &mut flags,
                default_session_id.as_deref(),
            )?,
            mailbox_id: flags.take_required("--mailbox-id")?,
            after_sequence: flags.take_optional_u64("--after")?,
            limit: flags.take_optional_u64("--limit")?,
        },
        ("mailbox", "read-message") => CoordinationCliCommand::MailboxReadMessage {
            as_session: take_coordination_cli_session_id(
                &mut flags,
                default_session_id.as_deref(),
            )?,
            message_id: flags.take_required("--message-id")?,
        },
        ("mailbox", "acknowledge") if flags.values.contains_key("--receipt") => {
            CoordinationCliCommand::MailboxAcknowledgeReceipt {
                as_session: take_coordination_cli_session_id(
                    &mut flags,
                    default_session_id.as_deref(),
                )?,
                mailbox_id: flags.take_required("--mailbox-id")?,
                receipt: flags.take_required("--receipt")?,
                no_continuation: flags.values.remove("--no-continuation").is_some(),
            }
        }
        ("mailbox", "acknowledge") => CoordinationCliCommand::MailboxAcknowledge {
            as_session: take_coordination_cli_session_id(
                &mut flags,
                default_session_id.as_deref(),
            )?,
            mailbox_id: flags.take_required("--mailbox-id")?,
            expected_processed_through: flags.take_required_u64("--expected")?,
            processed_through: flags.take_required_u64("--through")?,
        },
        ("sessions", "") | ("mailbox", "") | ("federation", "") => {
            return Err(coordination_cli_usage_error(format!(
                "`termal {group}` needs a subcommand"
            )));
        }
        _ => {
            return Err(coordination_cli_usage_error(format!(
                "unknown command `termal {command_label}`"
            )));
        }
    };
    flags.finish(&command_label)?;
    Ok(CoordinationCliInvocation {
        command,
        json,
        base_url,
    })
}

/// Reads at most the backend body cap plus one byte, so an oversized file or
/// stream is refused here without being buffered whole.
fn read_coordination_cli_message_bounded(
    reader: impl std::io::Read,
    label: &str,
) -> Result<String> {
    let mut bytes = Vec::new();
    let mut limited = std::io::Read::take(reader, MAX_MAILBOX_BODY_BYTES as u64 + 1);
    std::io::Read::read_to_end(&mut limited, &mut bytes)
        .map_err(|err| coordination_cli_usage_error(format!("failed to read {label}: {err}")))?;
    if bytes.len() > MAX_MAILBOX_BODY_BYTES {
        return Err(coordination_cli_usage_error(format!(
            "{label} exceeds the mailbox body limit of {MAX_MAILBOX_BODY_BYTES} bytes"
        )));
    }
    String::from_utf8(bytes)
        .map_err(|_| coordination_cli_usage_error(format!("{label} is not valid UTF-8")))
}

/// Reads the message body for `mailbox send`. Files and stdin are read through
/// the bounded reader; a leading UTF-8 byte-order mark (common in files written
/// by Windows editors) is dropped; an empty body or one above the backend cap
/// is a usage error because the backend would reject it anyway, and nothing is
/// sent.
fn resolve_coordination_cli_message(source: &CoordinationCliMessageSource) -> Result<String> {
    let text = match source {
        CoordinationCliMessageSource::Inline(text) => text.clone(),
        CoordinationCliMessageSource::File(path) => {
            let label = format!("--message-file `{}`", path.display());
            let file = fs::File::open(path).map_err(|err| {
                coordination_cli_usage_error(format!("failed to read {label}: {err}"))
            })?;
            read_coordination_cli_message_bounded(file, &label)?
        }
        CoordinationCliMessageSource::Stdin => {
            read_coordination_cli_message_bounded(io::stdin().lock(), "the message from stdin")?
        }
    };
    let text = text
        .strip_prefix('\u{feff}')
        .map(str::to_owned)
        .unwrap_or(text);
    if text.trim().is_empty() {
        return Err(coordination_cli_usage_error("the message is empty"));
    }
    if text.len() > MAX_MAILBOX_BODY_BYTES {
        return Err(coordination_cli_usage_error(format!(
            "the message is {} bytes; the mailbox body limit is {MAX_MAILBOX_BODY_BYTES} bytes",
            text.len()
        )));
    }
    Ok(text)
}

fn coordination_cli_bridge(as_session: &str, base_url: &str) -> Result<TermalDelegationMcpBridge> {
    // The bridge validates the id as a path segment; a rejection here is an
    // argument problem, not a request failure.
    TermalDelegationMcpBridge::new(as_session.to_owned(), base_url.to_owned())
        .map_err(|err| coordination_cli_usage_error(format!("{err:#}")))
}

/// Mirrors the peer-tool gate of the MCP bridge with exact reasons: a
/// delegation child is refused, an unknown caller is refused, and an
/// unreachable backend is reported as such instead of being mistaken for a
/// child.
fn ensure_coordination_cli_root_caller(
    bridge: &TermalDelegationMcpBridge,
    as_session: &str,
    base_url: &str,
) -> Result<()> {
    match bridge.caller_classification() {
        Ok(classification) if classification.is_delegation_child => bail!(
            "`{as_session}` is a delegation-child session; coordination commands are \
             restricted to root sessions, exactly like the peer MCP tools"
        ),
        Ok(_) => Ok(()),
        Err(CallerClassificationFailure::BackendUnavailable(detail)) => bail!(
            "TermAl server at `{base_url}` is unreachable or returned an unusable state \
             snapshot: {detail}"
        ),
        Err(CallerClassificationFailure::SessionNotVisible) => bail!(
            "`{as_session}` is not a session known to the TermAl server at `{base_url}`; \
             run `termal sessions list` to see the root session ids"
        ),
    }
}

/// The only way a mailbox command obtains a bridge: construction and the
/// root-caller guard are one step, so no code path can reach a mailbox
/// request with an unchecked identity.
fn coordination_cli_authorized_bridge(
    as_session: &str,
    base_url: &str,
) -> Result<TermalDelegationMcpBridge> {
    let bridge = coordination_cli_bridge(as_session, base_url)?;
    ensure_coordination_cli_root_caller(&bridge, as_session, base_url)?;
    Ok(bridge)
}

/// Rejects a successful response whose shape is not what the corresponding
/// MCP tool promises, so a malformed 2xx cannot exit 0 as an empty listing or
/// a row of dashes. Mailbox payloads are checked with the wire types
/// themselves; the session inventory is checked field by field because the
/// bridge builds it from a state snapshot.
pub(crate) fn validate_coordination_cli_output(
    command: &CoordinationCliCommand,
    output: &Value,
) -> Result<()> {
    let unusable = |detail: String| anyhow!("the server returned an unusable response: {detail}");
    match command {
        CoordinationCliCommand::Help => Ok(()),
        CoordinationCliCommand::MailboxTestSend { ordinary, .. } => {
            validate_coordination_cli_output(ordinary, output)
        }
        CoordinationCliCommand::FederationStatus { .. } => {
            if output
                .get("federation")
                .and_then(Value::as_object)
                .is_none()
                || output.get("hostUtilization").is_none()
                || !matches!(
                    output.get("hostUtilizationStatus"),
                    Some(Value::Null | Value::Number(_))
                )
            {
                bail!("unusable federation status response");
            }
            Ok(())
        }
        CoordinationCliCommand::SessionsResumePaused { .. } => {
            let sessions = output
                .get("sessions")
                .and_then(Value::as_array)
                .ok_or_else(|| unusable("`sessions` is missing or not an array".to_owned()))?;
            for (index, session) in sessions.iter().enumerate() {
                if !matches!(session.get("sessionId"), Some(Value::String(_)))
                    || !matches!(session.get("action"), Some(Value::String(_)))
                {
                    return Err(unusable(format!(
                        "sessions[{index}] has no sessionId or action"
                    )));
                }
            }
            if output
                .get("pausedDelegationSessionsNotShown")
                .and_then(Value::as_u64)
                .is_none()
            {
                return Err(unusable(
                    "`pausedDelegationSessionsNotShown` is missing".to_owned(),
                ));
            }
            Ok(())
        }
        CoordinationCliCommand::SessionsList { .. } => {
            let sessions = output
                .get("sessions")
                .and_then(Value::as_array)
                .ok_or_else(|| unusable("`sessions` is missing or not an array".to_owned()))?;
            for (index, session) in sessions.iter().enumerate() {
                let has_id = session
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.trim().is_empty());
                if !has_id {
                    return Err(unusable(format!("sessions[{index}] has no sessionId")));
                }
                // The bridge emits every attribute key, null when the state
                // snapshot lacks it; a missing key means the contract broke.
                for key in ["name", "agent", "status", "workdir", "preview"] {
                    if !matches!(session.get(key), Some(Value::Null) | Some(Value::String(_))) {
                        return Err(unusable(format!(
                            "sessions[{index}].{key} is missing or not a string"
                        )));
                    }
                }
            }
            Ok(())
        }
        CoordinationCliCommand::MailboxList { .. } => {
            let mailboxes = output
                .get("mailboxes")
                .cloned()
                .ok_or_else(|| unusable("`mailboxes` is missing".to_owned()))?;
            serde_json::from_value::<Vec<MailboxSummary>>(mailboxes)
                .map_err(|err| unusable(format!("mailboxes: {err}")))?;
            coordination_cli_mailbox_unavailability(output)?;
            Ok(())
        }
        CoordinationCliCommand::MailboxSend { .. } => {
            serde_json::from_value::<MailboxAppendReceipt>(output.clone())
                .map_err(|err| unusable(format!("send receipt: {err}")))?;
            let has_target = output
                .get("sessionId")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.trim().is_empty());
            if !has_target {
                return Err(unusable("send receipt has no sessionId".to_owned()));
            }
            Ok(())
        }
        CoordinationCliCommand::MailboxRead { .. } => {
            if !output
                .get("mailboxId")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.trim().is_empty())
            {
                return Err(unusable("`mailboxId` is missing".to_owned()));
            }
            // The bridge omits the body of the reader's own sends and marks
            // them `bodyOmitted: true`, as the MCP read tool does. Such a
            // message is checked against the wire type with a stand-in body,
            // so every other field is still required; the stand-in never
            // reaches the printed output.
            let mut checked = output.clone();
            if let Some(messages) = checked.get_mut("messages").and_then(Value::as_array_mut) {
                for (index, message) in messages.iter_mut().enumerate() {
                    let Some(object) = message.as_object_mut() else {
                        continue;
                    };
                    match object.remove("bodyOmitted") {
                        None => {}
                        Some(Value::Bool(true)) => {
                            if object.contains_key("body") {
                                return Err(unusable(format!(
                                    "messages[{index}] has a body but says bodyOmitted"
                                )));
                            }
                            object.insert("body".to_owned(), Value::String(String::new()));
                        }
                        Some(_) => {
                            return Err(unusable(format!(
                                "messages[{index}].bodyOmitted is not true"
                            )));
                        }
                    }
                }
            }
            serde_json::from_value::<MailboxReadResponse>(checked)
                .map(|_| ())
                .map_err(|err| unusable(format!("mailbox read: {err}")))
        }
        CoordinationCliCommand::MailboxReadMessage { .. } => {
            serde_json::from_value::<MailboxMessage>(output.clone())
                .map(|_| ())
                .map_err(|err| unusable(format!("message: {err}")))
        }
        CoordinationCliCommand::MailboxAcknowledge { .. }
        | CoordinationCliCommand::MailboxAcknowledgeReceipt { .. } => {
            serde_json::from_value::<MailboxSummary>(output.clone())
                .map(|_| ())
                .map_err(|err| unusable(format!("mailbox summary: {err}")))
        }
    }
}

/// Backend diagnostics can quote peer-controlled text (a hostile message may
/// be echoed inside a server error), so every failure that is not one of our
/// own usage errors is flattened to a single sanitized line before `main`
/// prints it on stderr. Usage errors keep their multi-line usage text.
fn sanitize_coordination_cli_failure(err: anyhow::Error) -> anyhow::Error {
    if err.downcast_ref::<CoordinationCliUsageError>().is_some() {
        return err;
    }
    anyhow!(
        "{}",
        sanitize_coordination_cli_text(&format!("{err:#}"), false)
    )
}

/// A consumer that stopped reading (`termal ... | head`) is not a failure.
fn coordination_cli_error_is_broken_pipe(err: &anyhow::Error) -> bool {
    err.downcast_ref::<io::Error>()
        .is_some_and(|io_error| io_error.kind() == io::ErrorKind::BrokenPipe)
        || err
            .downcast_ref::<serde_json::Error>()
            .and_then(serde_json::Error::io_error_kind)
            .is_some_and(|kind| kind == io::ErrorKind::BrokenPipe)
}

/// Executes one command against `base_url` and returns the same JSON the
/// corresponding MCP tool would return.
pub(crate) fn execute_coordination_cli(
    command: &CoordinationCliCommand,
    base_url: &str,
) -> Result<Value> {
    execute_coordination_cli_with_test_request(command, base_url, None)
}

fn execute_coordination_cli_with_test_request(
    command: &CoordinationCliCommand,
    base_url: &str,
    test_request: Option<&MailboxTestRequest>,
) -> Result<Value> {
    match command {
        CoordinationCliCommand::Help => Ok(json!({ "usage": coordination_cli_usage() })),
        CoordinationCliCommand::MailboxTestSend {
            ordinary,
            test_request,
        } => execute_coordination_cli_with_test_request(ordinary, base_url, Some(test_request)),
        CoordinationCliCommand::FederationStatus { as_session } => {
            coordination_cli_authorized_bridge(as_session, base_url)?
                .tool_federation_status(json!({}))
        }
        CoordinationCliCommand::SessionsResumePaused { dry_run } => {
            coordination_cli_bridge(COORDINATION_CLI_INVENTORY_CALLER_ID, base_url)?
                .resume_paused_queues(*dry_run)
        }
        CoordinationCliCommand::SessionsList { as_session } => {
            let caller = as_session
                .as_deref()
                .unwrap_or(COORDINATION_CLI_INVENTORY_CALLER_ID);
            let bridge = coordination_cli_bridge(caller, base_url)?;
            if let Some(as_session) = as_session {
                ensure_coordination_cli_root_caller(&bridge, as_session, base_url)?;
            }
            bridge.tool_list_sessions(json!({}))
        }
        CoordinationCliCommand::MailboxList { as_session } => {
            let bridge = coordination_cli_authorized_bridge(as_session, base_url)?;
            bridge.tool_list_mailboxes(json!({}))
        }
        CoordinationCliCommand::MailboxSend {
            as_session,
            to,
            message,
            idempotency_key,
            topic,
            state_stamp,
            class,
        } => {
            // Resolve the body before touching the network so a bad file path
            // sends nothing and stays a usage error.
            let message = resolve_coordination_cli_message(message)?;
            let bridge = coordination_cli_authorized_bridge(as_session, base_url)?;
            let mut arguments = serde_json::Map::new();
            arguments.insert("sessionId".to_owned(), Value::String(to.clone()));
            arguments.insert("message".to_owned(), Value::String(message));
            arguments.insert(
                "idempotencyKey".to_owned(),
                Value::String(idempotency_key.clone()),
            );
            for (name, value) in [
                ("topic", topic),
                ("stateStamp", state_stamp),
                ("class", class),
            ] {
                if let Some(value) = value {
                    arguments.insert(name.to_owned(), Value::String(value.clone()));
                }
            }
            if let Some(test_request) = test_request {
                arguments.insert(
                    "testRequest".to_owned(),
                    serde_json::to_value(test_request)?,
                );
            }
            bridge.tool_send_to_session(Value::Object(arguments))
        }
        CoordinationCliCommand::MailboxRead {
            as_session,
            mailbox_id,
            after_sequence,
            limit,
        } => {
            let bridge = coordination_cli_authorized_bridge(as_session, base_url)?;
            let mut arguments = serde_json::Map::new();
            arguments.insert("mailboxId".to_owned(), Value::String(mailbox_id.clone()));
            if let Some(after_sequence) = after_sequence {
                arguments.insert("afterSequence".to_owned(), json!(after_sequence));
            }
            if let Some(limit) = limit {
                arguments.insert("limit".to_owned(), json!(limit));
            }
            bridge.tool_read_mailbox(Value::Object(arguments))
        }
        CoordinationCliCommand::MailboxReadMessage {
            as_session,
            message_id,
        } => {
            let bridge = coordination_cli_authorized_bridge(as_session, base_url)?;
            bridge.tool_read_mailbox_message(json!({ "messageId": message_id }))
        }
        CoordinationCliCommand::MailboxAcknowledgeReceipt {
            as_session,
            mailbox_id,
            receipt,
            no_continuation,
        } => {
            let bridge = coordination_cli_authorized_bridge(as_session, base_url)?;
            let mut arguments = json!({"mailboxId":mailbox_id,"receipt":receipt});
            if *no_continuation {
                arguments["noContinuation"] = json!(true);
            }
            bridge.tool_acknowledge_mailbox(arguments)
        }
        CoordinationCliCommand::MailboxAcknowledge {
            as_session,
            mailbox_id,
            expected_processed_through,
            processed_through,
        } => {
            let bridge = coordination_cli_authorized_bridge(as_session, base_url)?;
            bridge.tool_acknowledge_mailbox(json!({
                "mailboxId": mailbox_id,
                "expectedProcessedThrough": expected_processed_through,
                "processedThrough": processed_through,
            }))
        }
    }
}

/// Strips terminal control characters from peer- or server-controlled text
/// before it reaches a terminal. Mailbox bodies, topics, previews and names
/// are untrusted input, and the backend accepts control bytes in them, so a
/// hostile peer could otherwise smuggle ESC/CSI/OSC sequences (title changes,
/// hyperlinks, cursor games) into the operator's terminal. Every control
/// character — C0, DEL and C1 alike, so no escape introducer survives —
/// becomes U+FFFD; only a message body keeps its newlines and tabs, because
/// it is printed as a block of its own. Metadata rendered on a single line
/// (topics, stamps, previews, names, ids, paths) loses them too, so a peer
/// cannot forge extra lines or columns in the human output. `--json` output
/// is unaffected: serde escapes it.
fn sanitize_coordination_cli_text(text: &str, keep_line_structure: bool) -> String {
    text.chars()
        .map(|ch| {
            if (keep_line_structure && (ch == '\n' || ch == '\t')) || !ch.is_control() {
                ch
            } else {
                '\u{FFFD}'
            }
        })
        .collect()
}

/// Single-line metadata rendering of a JSON field: control characters,
/// newlines and tabs included, become U+FFFD.
fn coordination_cli_field(value: &Value, key: &str) -> String {
    match value.get(key) {
        None | Some(Value::Null) => "-".to_owned(),
        Some(Value::String(text)) => sanitize_coordination_cli_text(text, false),
        Some(other) => sanitize_coordination_cli_text(&other.to_string(), false),
    }
}

/// Block rendering of a message body: line structure is kept, every other
/// control character becomes U+FFFD.
fn coordination_cli_body(message: &Value) -> String {
    if message.get("bodyOmitted") == Some(&Value::Bool(true)) {
        return format!(
            "(body omitted: your own message; read it with `termal mailbox read-message --message-id {}`)",
            coordination_cli_field(message, "id")
        );
    }
    match message.get("body") {
        Some(Value::String(text)) => sanitize_coordination_cli_text(text, true),
        _ => "-".to_owned(),
    }
}

fn render_coordination_cli_message(message: &Value, out: &mut impl Write) -> Result<()> {
    writeln!(
        out,
        "#{} {} from {} ({}) to {} ({}) [{}]",
        coordination_cli_field(message, "sequence"),
        coordination_cli_field(message, "createdAt"),
        coordination_cli_field(message, "senderName"),
        coordination_cli_field(message, "senderSessionId"),
        coordination_cli_field(message, "targetName"),
        coordination_cli_field(message, "targetSessionId"),
        coordination_cli_field(message, "class"),
    )?;
    writeln!(out, "  id: {}", coordination_cli_field(message, "id"))?;
    if message.get("topic").and_then(Value::as_str).is_some() {
        writeln!(out, "  topic: {}", coordination_cli_field(message, "topic"))?;
    }
    if message.get("stateStamp").and_then(Value::as_str).is_some() {
        writeln!(
            out,
            "  stateStamp: {}",
            coordination_cli_field(message, "stateStamp")
        )?;
    }
    writeln!(
        out,
        "  notificationState: {}",
        coordination_cli_field(message, "notificationState")
    )?;
    // Only an exact read carries the current projection; its summary opens
    // with "As of <observedAt>:".
    if let Some(current) = message
        .get("currentStatus")
        .filter(|value| value.is_object())
    {
        writeln!(
            out,
            "  current status: {}",
            coordination_cli_field(current, "summary")
        )?;
        writeln!(
            out,
            "  recipientAcknowledged: {}",
            coordination_cli_field(current, "recipientAcknowledged")
        )?;
        if let Some(relay) = current
            .get("relayProgress")
            .filter(|value| value.is_object())
        {
            writeln!(
                out,
                "  home queue admission confirmed: {} (observed {})",
                coordination_cli_field(relay, "homeQueueAdmissionConfirmed"),
                coordination_cli_field(relay, "homeObservedAt")
            )?;
            if let Some(target) = relay.get("target").filter(|value| value.is_object()) {
                writeln!(
                    out,
                    "  target progress: {} (observed {})",
                    coordination_cli_field(target, "availability"),
                    coordination_cli_field(target, "observedAt")
                )?;
                if target.get("availability").and_then(Value::as_str) == Some("observed") {
                    writeln!(
                        out,
                        "  queue admission recorded: {}; provider handoff recorded: {}; currently queued: {}",
                        coordination_cli_field(target, "queueAdmissionRecorded"),
                        coordination_cli_field(target, "providerHandoffRecorded"),
                        coordination_cli_field(target, "currentlyQueued")
                    )?;
                    writeln!(
                        out,
                        "  observed target holds: {}",
                        coordination_cli_field(target, "currentSessionHolds")
                    )?;
                } else {
                    writeln!(
                        out,
                        "  target unavailable: {}",
                        coordination_cli_field(target, "reason")
                    )?;
                }
                writeln!(
                    out,
                    "  recovery: {}",
                    coordination_cli_field(target, "recovery")
                )?;
            }
        }
    }
    writeln!(out)?;
    writeln!(out, "{}", coordination_cli_body(message))?;
    writeln!(out)?;
    Ok(())
}

fn coordination_cli_mailbox_unavailability(output: &Value) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    let describe = |entry: &Value, identity: &str, label: &str| -> Result<String> {
        let host = entry
            .get(identity)
            .and_then(|identity| {
                if identity.get("host").is_some() {
                    identity.get("host")
                } else {
                    Some(identity)
                }
            })
            .and_then(|host| host.get("hostId"))
            .and_then(Value::as_str)
            .filter(|host| !host.trim().is_empty())
            .ok_or_else(|| {
                anyhow!(
                    "the server returned an unusable response: missing unavailable {label} identity"
                )
            })?;
        let status = entry
            .get("status")
            .and_then(Value::as_u64)
            .filter(|status| (400..600).contains(status))
            .ok_or_else(|| {
                anyhow!(
                    "the server returned an unusable response: invalid unavailable {label} status"
                )
            })?;
        let error = entry
            .get("error")
            .and_then(Value::as_str)
            .filter(|error| !error.trim().is_empty())
            .ok_or_else(|| {
                anyhow!(
                    "the server returned an unusable response: missing unavailable {label} error"
                )
            })?;
        if entry.get("availability").and_then(Value::as_str) != Some("unavailable_unverified") {
            return Err(anyhow!(
                "the server returned an unusable response: invalid unavailable {label} classification"
            ));
        }
        Ok(format!(
            "unavailable {label} {}: HTTP {status} {}",
            sanitize_coordination_cli_text(host, false),
            sanitize_coordination_cli_text(error, false)
        ))
    };
    if let Some(homes) = output.get("unavailableRelayHomes") {
        let homes = homes.as_array().ok_or_else(|| {
            anyhow!(
                "the server returned an unusable response: unavailableRelayHomes is not an array"
            )
        })?;
        for home in homes {
            lines.push(describe(home, "home", "relay home")?);
        }
    }
    if let Some(domain) = output
        .get("unavailableCentralDomain")
        .filter(|value| !value.is_null())
    {
        lines.push(describe(domain, "central", "central domain")?);
    }
    Ok(lines)
}

/// Concise human rendering used when `--json` is absent. The JSON form is the
/// stable contract; this text may change.
pub(crate) fn render_coordination_cli_output(
    command: &CoordinationCliCommand,
    output: &Value,
    out: &mut impl Write,
) -> Result<()> {
    match command {
        CoordinationCliCommand::Help => writeln!(out, "{}", coordination_cli_usage())?,
        CoordinationCliCommand::MailboxTestSend { ordinary, .. } => {
            return render_coordination_cli_output(ordinary, output, out);
        }
        CoordinationCliCommand::FederationStatus { .. } => {
            writeln!(out, "{}", serde_json::to_string_pretty(output)?)?;
        }
        CoordinationCliCommand::SessionsResumePaused { dry_run } => {
            let sessions = output
                .get("sessions")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            if sessions.is_empty() {
                writeln!(out, "no paused root sessions")?;
            }
            for session in sessions {
                let reason = session
                    .get("queuePauseReason")
                    .map(|reason| {
                        let cause = coordination_cli_field(reason, "cause");
                        match reason.get("failureKind").and_then(Value::as_str) {
                            Some(kind) => format!("{cause}/{kind}"),
                            None => cause,
                        }
                    })
                    .unwrap_or_else(|| "-".to_owned());
                let action = match session.get("skipReason").and_then(Value::as_str) {
                    Some(skip) => format!("skip ({skip})"),
                    None if *dry_run => "would resume".to_owned(),
                    None => match session.get("outcome").and_then(Value::as_str) {
                        Some("failed") => {
                            format!("failed: {}", coordination_cli_field(session, "error"))
                        }
                        Some("stillPaused") => "still paused".to_owned(),
                        Some("notStarted") => {
                            "not started: the run's time budget ran out; run it again".to_owned()
                        }
                        Some(outcome) => outcome.to_owned(),
                        None => "-".to_owned(),
                    },
                };
                let summary = session
                    .get("queuePauseReason")
                    .map(|reason| coordination_cli_field(reason, "summary"))
                    .unwrap_or_else(|| "-".to_owned());
                writeln!(
                    out,
                    "{}\t{}\t{}\t{}\t{}",
                    coordination_cli_field(session, "sessionId"),
                    coordination_cli_field(session, "name"),
                    reason,
                    action,
                    summary,
                )?;
            }
            let hidden = output
                .get("pausedDelegationSessionsNotShown")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if hidden > 0 {
                writeln!(
                    out,
                    "{hidden} paused delegation session(s) not shown; their parents own them"
                )?;
            }
        }
        CoordinationCliCommand::SessionsList { .. } => {
            let sessions = output
                .get("sessions")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            if sessions.is_empty() {
                writeln!(out, "no root sessions")?;
            }
            for session in sessions {
                let role = session
                    .get("role")
                    .and_then(Value::as_str)
                    .map(|value| sanitize_coordination_cli_text(value, false))
                    .filter(|value| !value.is_empty());
                if let Some(role) = role {
                    writeln!(
                        out,
                        "{}\t{}\t{}\t{}\t{}\trole={}",
                        coordination_cli_field(session, "sessionId"),
                        coordination_cli_field(session, "agent"),
                        coordination_cli_field(session, "status"),
                        coordination_cli_field(session, "name"),
                        coordination_cli_field(session, "workdir"),
                        role,
                    )?;
                } else {
                    writeln!(
                        out,
                        "{}\t{}\t{}\t{}\t{}",
                        coordination_cli_field(session, "sessionId"),
                        coordination_cli_field(session, "agent"),
                        coordination_cli_field(session, "status"),
                        coordination_cli_field(session, "name"),
                        coordination_cli_field(session, "workdir"),
                    )?;
                }
            }
        }
        CoordinationCliCommand::MailboxList { as_session } => {
            let unavailable = coordination_cli_mailbox_unavailability(output)?;
            let mailboxes = output
                .get("mailboxes")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            if !unavailable.is_empty() {
                writeln!(
                    out,
                    "partial mailbox list for {as_session}; unavailable authority is not empty history"
                )?;
                for refusal in unavailable {
                    writeln!(out, "{refusal}")?;
                }
            } else if mailboxes.is_empty() {
                writeln!(out, "no mailboxes for {as_session}")?;
            }
            for mailbox in mailboxes {
                let participants = mailbox
                    .get("participants")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let own_cursor = participants
                    .iter()
                    .find(|participant| {
                        participant.get("sessionId").and_then(Value::as_str) == Some(as_session)
                    })
                    .map(|participant| coordination_cli_field(participant, "processedThrough"))
                    .unwrap_or_else(|| "-".to_owned());
                writeln!(
                    out,
                    "{}\tlatest #{}\tunread {}\tprocessedThrough {}",
                    coordination_cli_field(mailbox, "id"),
                    coordination_cli_field(mailbox, "latestSequence"),
                    coordination_cli_field(mailbox, "unreadCount"),
                    own_cursor,
                )?;
                for participant in participants {
                    writeln!(
                        out,
                        "  {} ({}) processedThrough {}",
                        coordination_cli_field(participant, "displayName"),
                        coordination_cli_field(participant, "sessionId"),
                        coordination_cli_field(participant, "processedThrough"),
                    )?;
                }
                if mailbox
                    .get("latestMessagePreview")
                    .and_then(Value::as_str)
                    .is_some()
                {
                    writeln!(
                        out,
                        "  latest: {}",
                        coordination_cli_field(mailbox, "latestMessagePreview")
                    )?;
                }
            }
        }
        // A receipt says the message is stored for the recipient; its wake
        // status is fixed at send time, so it is labelled as such and the
        // exact read that tells the current state is named.
        CoordinationCliCommand::MailboxSend { .. } => {
            writeln!(
                out,
                "stored for {} via {}: message {} #{} (duplicate {}, wake status at send time {}, unreadDepth {}, senderProcessedThrough {}, senderCursorAdvanced {})",
                coordination_cli_field(output, "sessionId"),
                coordination_cli_field(output, "mailboxId"),
                coordination_cli_field(output, "messageId"),
                coordination_cli_field(output, "sequence"),
                coordination_cli_field(output, "duplicate"),
                coordination_cli_field(output, "notificationDisposition"),
                coordination_cli_field(output, "unreadDepth"),
                coordination_cli_field(output, "senderProcessedThrough"),
                coordination_cli_field(output, "senderCursorAdvanced"),
            )?;
            // The host's own line, printed as sent; an older host sends none.
            if let Some(note) = output.get("receiptNote").and_then(Value::as_str) {
                writeln!(out, "  {}", sanitize_coordination_cli_text(note, false))?;
            }
        }
        CoordinationCliCommand::MailboxRead { mailbox_id, .. } => {
            writeln!(
                out,
                "{}: afterSequence {}, processedThrough {} (snapshot; reading does not acknowledge)",
                mailbox_id,
                coordination_cli_field(output, "afterSequence"),
                coordination_cli_field(output, "processedThrough"),
            )?;
            writeln!(
                out,
                "receipt {}, hasMore {}, nextAfterSequence {}",
                coordination_cli_field(output, "receipt"),
                coordination_cli_field(output, "hasMore"),
                coordination_cli_field(output, "nextAfterSequence")
            )?;
            if output.get("receiptState").is_some() {
                writeln!(
                    out,
                    "receipt state {}, readKey {}",
                    coordination_cli_field(output, "receiptState"),
                    coordination_cli_field(output, "readKey")
                )?;
            }
            let messages = output
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            if messages.is_empty() {
                writeln!(
                    out,
                    "no messages in {mailbox_id} after #{}",
                    coordination_cli_field(output, "afterSequence")
                )?;
            }
            for message in messages {
                render_coordination_cli_message(message, out)?;
            }
        }
        CoordinationCliCommand::MailboxReadMessage { .. } => {
            render_coordination_cli_message(output, out)?;
        }
        CoordinationCliCommand::MailboxAcknowledge { as_session, .. }
        | CoordinationCliCommand::MailboxAcknowledgeReceipt { as_session, .. } => writeln!(
            out,
            "acknowledged {} through #{} (latest #{}, unread {})",
            coordination_cli_field(output, "id"),
            output
                .get("participants")
                .and_then(Value::as_array)
                .and_then(|participants| participants
                    .iter()
                    .find(|p| p["sessionId"].as_str() == Some(as_session)))
                .map(|p| coordination_cli_field(p, "processedThrough"))
                .unwrap_or_else(|| "unknown".to_owned()),
            coordination_cli_field(output, "latestSequence"),
            coordination_cli_field(output, "unreadCount"),
        )?,
    }
    Ok(())
}

fn write_coordination_cli_output(
    invocation: &CoordinationCliInvocation,
    output: &Value,
) -> Result<()> {
    let mut stdout = io::stdout().lock();
    if invocation.json && !matches!(invocation.command, CoordinationCliCommand::Help) {
        serde_json::to_writer_pretty(&mut stdout, output)?;
        writeln!(stdout)?;
    } else {
        render_coordination_cli_output(&invocation.command, output, &mut stdout)?;
    }
    stdout.flush()?;
    Ok(())
}

/// Entry point for `termal sessions ...` / `termal mailbox ...`: executes the
/// command against the loopback API, validates the response shape, and
/// prints the result to stdout. Errors propagate to `main`, which prints them
/// on stderr and picks the exit code through `coordination_cli_exit_code`.
pub(crate) fn run_coordination_cli(invocation: CoordinationCliInvocation) -> Result<()> {
    let base_url = normalize_termal_http_base_url(
        invocation
            .base_url
            .clone()
            .unwrap_or_else(default_termal_http_base_url),
    );
    let output = execute_coordination_cli(&invocation.command, &base_url)
        .map_err(sanitize_coordination_cli_failure)?;
    validate_coordination_cli_output(&invocation.command, &output)
        .map_err(sanitize_coordination_cli_failure)?;
    match write_coordination_cli_output(&invocation, &output) {
        Err(err) if coordination_cli_error_is_broken_pipe(&err) => Ok(()),
        other => other.map_err(sanitize_coordination_cli_failure),
    }
}

#[cfg(test)]
mod tests;
