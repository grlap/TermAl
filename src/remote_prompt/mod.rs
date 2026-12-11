// The direct-prompt foundation: the identity values of a direct-prompt
// operation, their codecs, and the durable records of its intent and
// admission. No route is exposed here.
//
// One child per responsibility:
// - authority: the immutable identity values of a direct-prompt operation;
// - protocol: the route-local wire and at-rest codecs of those values;
// - storage_schema: the coordination tables for intents and receives;
// - journal: the intent and admission records in those tables: the intent
//   is written once, its evidence is updated by compare-and-swap;
// - projection: bounded decoding of projections of the PromptDelivery owner;
// - primary: the association the primary receipt keeps for a direct prompt.
//
// authority and protocol are named as modules, as in
// remote_prompt::authority::Intent and remote_prompt::protocol::OwnPrompt:
// their names are short and say what they are only together with the
// module's. The other four are private, and this module re-exports by name
// what the rest of termal takes from them.
//
// Does not own: permission, lifecycle, queueing or retry. Only the primary
// session queue runs a prompt, and runtime facts come from the primary
// PromptDelivery (src/prompt_queue/prompt_delivery.rs). Admission and
// policy over these values are in src/federation/prompt/.
//
// The children were files in src/, named remote_prompt_*.rs.

// The foundation is exercised by tests until the delivery routes are mounted.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod authority;
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod protocol;

mod journal;
mod primary;
mod projection;
mod storage_schema;

pub(crate) use self::journal::validate_remote_prompt_journals;
pub(crate) use self::primary::RemotePromptPrimaryAssociation;
pub(crate) use self::projection::REMOTE_PROMPT_STATUS_BYTES;
pub(crate) use self::storage_schema::remote_prompt_storage_schema_sql;

#[cfg(test)]
pub(crate) use self::{journal::*, primary::*, projection::*};
