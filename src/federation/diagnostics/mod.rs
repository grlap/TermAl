// Observations and diagnostics of the running federation: per-peer
// attestation status and worker progress, link events and the durable flag's
// history.
//
// One child per responsibility, as each file's own header states it:
// - attestation_status: redacted runtime attestation observations and
//   owner-generation status, and the methods that run a terminal event's
//   fence and record the event;
// - worker_observation: the current worker's redacted progress in the
//   existing attestation map;
// - link_diagnostics: bounded process-local copies of existing static link
//   observations;
// - durability_diagnostics: process-local metadata of the durable flag's
//   transitions and observed refusals, and the function through which
//   production code changes that flag once the state is constructed.
//
// The four are private. This module re-exports by name what production
// code in the rest of termal takes from them, and nothing more for tests.
//
// Does not own: the link state on which a terminal event's fence runs
// (src/federation/link/link.rs), the worker that reports its progress
// (src/federation/runtime/) or the registry view that shows the attestation
// observations (src/federation/registry/views.rs).
//
// The children were files in src/, named federation_<child>.rs.

mod attestation_status;
mod durability_diagnostics;
mod link_diagnostics;
mod worker_observation;

pub(crate) use self::attestation_status::FederationAttestationObservation;
pub(crate) use self::durability_diagnostics::FederationDurabilityDiagnostics;
pub(crate) use self::worker_observation::FederationWorkerReporter;
