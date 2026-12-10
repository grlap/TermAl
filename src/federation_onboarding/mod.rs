// Onboarding of a host into the federation: the central host's explicit
// checklist, the isolated probes it runs on a candidate host, and the
// durable record of what each check found. Onboarding verifies; it never
// provisions a host or activates membership.
//
// One child per responsibility:
// - protocol: the bounded onboarding probe payloads;
// - record: the named onboarding outcomes and their verification basis;
// - store: the durable checklist reports and probe wake outcomes;
// - archive: the retirement evidence for isolated onboarding probes;
// - probe: the fixed local identity and platform measurements;
// - engram: the adapter for the external Engram verification command;
// - routes: the authenticated metadata-only probe routes;
// - verify: the central host's off-lock onboarding checklist;
// - api: the operator-local enrollment, verification and diagnostic
//   entrypoints.
//
// Does not own: the links, enrollment records and transport between hosts
// (other federation_* folders in src/, among them src/federation_link/,
// src/federation_registry/ and src/federation_runtime/) or executor
// operations (src/federation_executor/).
//
// The children were files in src/, named federation_onboarding_*.rs.

mod api;
mod archive;
mod engram;
mod probe;
mod protocol;
mod record;
mod routes;
mod store;
mod verify;

pub(crate) use self::api::{
    enroll_federation_satellite, get_federation_onboarding_report,
    verify_federation_satellite_route,
};
pub(crate) use self::probe::FederationOnboardingIo;
pub(crate) use self::protocol::FederationOnboardingRpc;
pub(crate) use self::record::FederationQualifiedProbe;
pub(crate) use self::routes::{FederationOnboardingHost, federation_onboarding_routes};
pub(crate) use self::store::FederationOnboardingData;

#[cfg(test)]
pub(crate) use self::{api::*, archive::*, engram::*, probe::*, protocol::*, record::*, verify::*};
