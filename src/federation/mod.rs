// The federation of TermAl hosts. Each child's own header says what it
// owns; the lines below are shortened from those headers.
//
// Children:
// - control: timing and heartbeat of the federation control channel.
// - delivery: one federated mailbox delivery, from the sender's durable
//   intent to its one canonical outcome.
// - diagnostics: observations and diagnostics of the running federation.
// - entrypoints: the federation entry points: central activates a verified
//   satellite and places a mailbox on one of its sessions; the satellite
//   serves the binding commands a placement sends it.
// - executor: executor operations between hosts.
// - image_identity: immutable process-image capture and lazy running-image
//   diagnostics.
// - journal: local operator diagnostics.
// - link: the link between two enrolled hosts.
// - mailbox: the federation's central mailbox domain.
// - onboarding: onboarding of a host into the federation.
// - prompt: the permission policy of the federation's enqueueTextPrompt.
// - registry: the federation domain registry of this host.
// - rpc: machine-to-machine federation HTTP.
// - runtime: the federation worker.
// - security: authentication of the federation link between two hosts.
// - ssh: the SSH child of the federation transport.
//
// No child is re-exported here. Their items are named by path, as
// federation::<child>::item, or through the imports in main.rs.
//
// New file. Fifteen of the children were folders at the top of src/, each
// named federation_<child>/; image_identity was the file
// src/federation_image_identity.rs.

// Declared first, with macro_use: its macro reference_publication_observe is
// used outside it, and a macro_rules! name reaches only what is declared
// after the module that defines it. main.rs passes the macro on in turn.
#[macro_use]
pub(crate) mod mailbox;

pub(crate) mod control;
pub(crate) mod delivery;
pub(crate) mod diagnostics;
pub(crate) mod entrypoints;
pub(crate) mod executor;
pub(crate) mod image_identity;
pub(crate) mod journal;
pub(crate) mod link;
pub(crate) mod onboarding;
pub(crate) mod prompt;
pub(crate) mod registry;
pub(crate) mod rpc;
pub(crate) mod runtime;
pub(crate) mod security;
pub(crate) mod ssh;
