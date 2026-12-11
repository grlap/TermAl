// The permission policy of the federation's enqueueTextPrompt: the
// permission records inside FederationState, the predicates that say
// whether a permission, an identity and a proof are current, the
// authenticated observation of that policy between a pair of hosts, the
// capture of a caller's intent, and the local operator's adapters.
//
// One child per responsibility:
// - policy: the permission values within FederationState (the scope of a
//   prompt, the destination consent and the caller grant, and the bounded
//   set of them), their validation, the one rule by which a record
//   replaces a retained one, the identity of a session's native root,
//   and the durable mutations that issue a consent and revoke a
//   permission;
// - policy_current: the predicates that say whether a scope, a placement,
//   a permission, the grant and consent of a dispatch, and a caller's
//   intent are current; the check that a scope is the link's own; the
//   replay of a creation key as committed history; the validation of a
//   peer's policy reply and the freshness of that transient observation;
//   and the derivation of a scope and a permission identity from a
//   remote prompt's authority values;
// - policy_rpc: the bounded authenticated policy observations on the
//   existing pair transport: the request, its three operations and the
//   reply, the route that serves them, which production does not mount
//   yet, the read of a peer's policy, the record of an observed
//   revocation, and the issue of a caller grant, which needs the
//   destination's proof;
// - admission: the capture of a caller's prompt as an exact intent on
//   the source, the receiver's observation of the source's grant before
//   its first admission, the confirmation of a revocation with the peer,
//   and the checks that an issuer's proof is current and that an intent
//   is revoked;
// - operator: the local operator's routes over the federation mutation
//   owner, which production does not mount yet and which list the
//   permissions, issue a consent and a grant, revoke a permission and
//   confirm its revocation, and the derived view of the references a
//   caller holds.
//
// Does not own: the enrolment of peers or the creation of roots, the
// journal, queue and delivery of a remote prompt (the remote_prompt_*.rs
// files), or the executor (src/federation/executor/).
//
// The children were files in src/, named federation_prompt_*.rs.

mod admission;
mod operator;
mod policy;
mod policy_current;
mod policy_rpc;

pub(crate) use self::policy::FederationPromptPermissions;
pub(crate) use self::policy_rpc::{
    FEDERATION_PROMPT_POLICY_REQUEST_BYTES, FEDERATION_PROMPT_POLICY_ROUTE,
    FederationPromptPolicyRequest, federation_prompt_policy_unknown_outcome,
};

#[cfg(test)]
pub(crate) use self::{admission::*, operator::*, policy::*, policy_current::*, policy_rpc::*};
