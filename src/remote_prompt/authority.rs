//! Immutable direct-prompt operation identity values only.
//! Derived from the existing federation/session owner; no permission, registry,
//! session lifecycle, runtime, handoff or acceptance machine lives here.
//! Provenance: recovered value-only direct-prompt foundation.

use std::num::NonZeroU64;

use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NativeRoot {
    host: Uuid,
    epoch: NonZeroU64,
    session: String,
    creation: Uuid,
}

impl NativeRoot {
    pub(crate) fn components(&self) -> (Uuid, u64, &str, Uuid) {
        (self.host, self.epoch.get(), &self.session, self.creation)
    }

    pub(crate) fn new(
        host: Uuid,
        epoch: u64,
        session: String,
        creation: Uuid,
    ) -> Result<Self, Refusal> {
        if host.is_nil()
            || creation.is_nil()
            || session.is_empty()
            || session.len() > 160
            || session
                .chars()
                .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '/')
        {
            return Err(Refusal::InvalidIdentity);
        }
        Ok(Self {
            host,
            epoch: NonZeroU64::new(epoch).ok_or(Refusal::InvalidIdentity)?,
            session,
            creation,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DecisionIdentity {
    id: Uuid,
    generation: NonZeroU64,
}

impl DecisionIdentity {
    pub(crate) fn components(&self) -> (Uuid, u64) {
        (self.id, self.generation.get())
    }

    pub(crate) fn new(id: Uuid, generation: u64) -> Result<Self, Refusal> {
        if id.is_nil() {
            return Err(Refusal::InvalidIdentity);
        }
        Ok(Self {
            id,
            generation: NonZeroU64::new(generation).ok_or(Refusal::InvalidIdentity)?,
        })
    }
}

/// Durable identity excludes link incarnation, proof nonce and expiry. A
/// reconnect can refresh those transport facts, never these permission facts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AuthorityBasis {
    pub(crate) source: NativeRoot,
    pub(crate) target: NativeRoot,
    pub(crate) grant: DecisionIdentity,
    pub(crate) consent: DecisionIdentity,
    pub(crate) enrollment_generation: NonZeroU64,
    pub(crate) placement_generation: Option<NonZeroU64>,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Intent {
    basis: AuthorityBasis,
    reference: Uuid,
    client_key: String,
    text: String,
}

/// The immutable part retained after the delivery owner retires the payload.
/// This value can compare a retry, but cannot reconstruct or schedule a prompt.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RetainedIdentity {
    basis: AuthorityBasis,
    reference: Uuid,
    client_key: String,
    digest: [u8; 32],
}

impl std::fmt::Debug for RetainedIdentity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RetainedIdentity")
            .field("basis", &self.basis)
            .field("reference", &self.reference)
            .finish_non_exhaustive()
    }
}

fn validate_intent_identity(
    basis: &AuthorityBasis,
    reference: Uuid,
    client_key: &str,
) -> Result<(), Refusal> {
    if reference.is_nil()
        || basis.source.host == basis.target.host
        || client_key.is_empty()
        || client_key.len() > 160
        || client_key.chars().any(char::is_control)
    {
        return Err(Refusal::InvalidIdentity);
    }
    Ok(())
}

impl RetainedIdentity {
    pub(crate) fn new(
        basis: AuthorityBasis,
        reference: Uuid,
        client_key: String,
        digest: [u8; 32],
    ) -> Result<Self, Refusal> {
        validate_intent_identity(&basis, reference, &client_key)?;
        Ok(Self {
            basis,
            reference,
            client_key,
            digest,
        })
    }

    pub(crate) fn components(&self) -> (&AuthorityBasis, Uuid, &str, &[u8; 32]) {
        (&self.basis, self.reference, &self.client_key, &self.digest)
    }

    pub(crate) fn matches(&self, intent: &Intent) -> bool {
        self.basis == intent.basis
            && self.reference == intent.reference
            && self.client_key == intent.client_key
            && self.digest == intent.digest()
    }
}

impl std::fmt::Debug for Intent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Intent")
            .field("basis", &self.basis)
            .field("reference", &self.reference)
            .field("text_bytes", &self.text.len())
            .finish_non_exhaustive()
    }
}

impl Intent {
    pub(crate) fn components(&self) -> (&AuthorityBasis, Uuid, &str, &str) {
        (&self.basis, self.reference, &self.client_key, &self.text)
    }

    pub(crate) fn retained_identity(&self) -> RetainedIdentity {
        RetainedIdentity {
            basis: self.basis.clone(),
            reference: self.reference,
            client_key: self.client_key.clone(),
            digest: self.digest(),
        }
    }

    pub(crate) fn new(
        basis: AuthorityBasis,
        reference: Uuid,
        client_key: String,
        text: String,
    ) -> Result<Self, Refusal> {
        validate_intent_identity(&basis, reference, &client_key)?;
        Ok(Self {
            basis,
            reference,
            client_key,
            text,
        })
    }

    /// Logical identity, not an authentication MAC. Length-prefixed components
    /// preserve exact decoded UTF-8, including CR/LF and trailing whitespace.
    pub(crate) fn digest(&self) -> [u8; 32] {
        fn field(hash: &mut Sha256, bytes: &[u8]) {
            hash.update((bytes.len() as u64).to_be_bytes());
            hash.update(bytes);
        }
        fn root(hash: &mut Sha256, root: &NativeRoot) {
            field(hash, root.host.as_bytes());
            field(hash, &root.epoch.get().to_be_bytes());
            field(hash, root.session.as_bytes());
            field(hash, root.creation.as_bytes());
        }
        let mut hash = Sha256::new();
        field(&mut hash, b"termal.direct-prompt.intent.v1");
        root(&mut hash, &self.basis.source);
        root(&mut hash, &self.basis.target);
        for decision in [&self.basis.grant, &self.basis.consent] {
            field(&mut hash, decision.id.as_bytes());
            field(&mut hash, &decision.generation.get().to_be_bytes());
        }
        field(
            &mut hash,
            &self.basis.enrollment_generation.get().to_be_bytes(),
        );
        match self.basis.placement_generation {
            Some(generation) => {
                field(&mut hash, b"placement");
                field(&mut hash, &generation.get().to_be_bytes());
            }
            None => field(&mut hash, b"no-placement"),
        }
        field(&mut hash, self.reference.as_bytes());
        field(&mut hash, self.client_key.as_bytes());
        field(&mut hash, self.text.as_bytes());
        hash.finalize().into()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    InvalidIdentity,
}

#[cfg(test)]
#[path = "../tests/remote_prompt_authority.rs"]
mod tests;
