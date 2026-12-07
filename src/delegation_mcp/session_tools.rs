// Sessions as the bridge reaches them: resolving a session reference (an
// id, a name or a federation mailbox handle) to the target a request
// names, which the backend then admits or refuses; listing peer
// sessions; and the paused-queue resume request the coordination CLI
// makes. New file, split from delegation_mcp.rs.

use crate::delegation_mcp::bridge::TermalDelegationMcpBridge;
use crate::delegation_mcp::caller::{delegation_child_session_ids, is_root_peer_session};
use crate::federation_mailbox_alias::FederationMailboxAlias;
use crate::federation_mailbox_bridge::{
    mailbox_peer_session_listing, mailbox_reference_handle,
    resolve_domain_mailbox_reference_with_basis,
};
use crate::federation_mailbox_participation::federation_directory_alias_available;
use crate::queue_resume_all::RESUME_PAUSED_CALL_TIMEOUT;
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

impl TermalDelegationMcpBridge {
    /// Resolves a peer session reference (an id or a name) to a VALIDATED target id.
    ///
    /// `mailbox-reference-` is reserved for typed federation mailbox handles and
    /// resolves with fresh proof before sending the canonical participant id.
    /// Other values prefixed `session-` are TermAl ids; remaining values are names matched
    /// case-insensitively via /api/state, across ALL projects (peer sessions frequently live
    /// in different projects). This is why a bare name — and the external Codex thread uuid
    /// shown in the UI — 404 without it. Ambiguous names and no match both return a guiding
    /// error.
    ///
    /// Exact ids skip target discovery through `/api/state`. The peer-tool gate performs one
    /// fail-safe caller-eligibility lookup and caches that immutable classification for the
    /// bridge lifetime, so sustained exact-id traffic does not serialize full state per
    /// message. The sender id remains path-validated by bridge construction, the target id is
    /// sent only as JSON. The backend validates native peers, or proves an explicit remote
    /// host/native locator through authenticated relay; hidden/child/missing targets are refused.
    /// Names still require
    /// the live root-session inventory for case-insensitive and ambiguity-aware resolution.
    pub(crate) fn resolve_session_reference(&self, reference: &str) -> Result<String> {
        if let Some(handle) = mailbox_reference_handle(reference)? {
            let value = self.get_json(&format!(
                "/api/sessions/{}/mailbox-references/{handle}/resolve",
                self.serving_session_id,
            ))?;
            let participant = value["participantId"]
                .as_str()
                .filter(|id| id.starts_with("domain-session-"))
                .ok_or_else(|| anyhow!("invalid mailbox reference resolution"))?;
            if value["id"].as_str() != Some(handle.as_str())
                || value["kind"] != "federationMailboxReference"
            {
                bail!("mailbox reference resolution identity mismatch");
            }
            return Ok(participant.to_owned());
        }
        if reference.starts_with("domain-session-") || reference.starts_with("relay-principal-") {
            return Ok(reference.to_owned());
        }
        if reference.starts_with("session-") {
            if reference == self.serving_session_id {
                bail!(
                    "`{reference}` is this session — termal_send_to_session delivers to a PEER \
                     session, not to yourself"
                );
            }
            return Ok(reference.to_owned());
        }

        // Keep the explicit native locator for backend relay admission. Turning
        // it into a domain principal would change delivery and wake ownership.
        if matches!(
            FederationMailboxAlias::parse(reference, None),
            Ok(FederationMailboxAlias::HostNative { .. })
        ) {
            return Ok(reference.to_owned());
        }
        let state = self.get_json("/api/state")?;
        if let Some((participants, unavailable, basis)) =
            self.domain_mailbox_participants_with_basis(&state, true)?
        {
            if !federation_directory_alias_available(reference, &unavailable, basis.as_ref()) {
                bail!(
                    "mailbox alias inventory is unavailable; use a known exact participant id or an explicit host: target on an available host"
                );
            }
            let target = resolve_domain_mailbox_reference_with_basis(
                &participants,
                reference,
                &self.serving_session_id,
                basis.as_ref(),
            )?;
            // A friendly display name must not silently select domain mail,
            // whose wake authority differs from the native session's mailbox.
            // Explicit domain aliases and ids keep their existing meaning.
            if target.starts_with("domain-session-")
                && !reference.starts_with("name:")
                && !reference.starts_with("host:")
            {
                let row = participants
                    .iter()
                    .find(|row| row["sessionId"] == target)
                    .ok_or_else(|| anyhow!("resolved mailbox participant is missing"))?;
                // Discovery already selects the usable native spelling for
                // this caller's role, or a domain id for sibling satellites.
                let native = row["name"].as_str().unwrap_or("");
                if native.starts_with("session-")
                    || matches!(
                        FederationMailboxAlias::parse(native, None),
                        Ok(FederationMailboxAlias::HostNative { .. })
                    )
                {
                    bail!(
                        "display-name send refused before saving; use exact native target `{native}`, or the exact domain principal id for intentional domain delivery"
                    );
                }
                bail!(
                    "display-name send refused before saving; no native route is listed for this peer from this host. For intentional domain delivery use exact principal `{target}`; domain delivery does not guarantee a native wake"
                );
            }
            return Ok(target);
        }
        let delegation_child_ids = delegation_child_session_ids(&state);
        let sessions = state
            .get("sessions")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut matches = sessions
            .iter()
            // Root sessions only — use both the direct parent link and the
            // durable delegation inventory so a stale/missing denormalized
            // link cannot turn a child into a peer target.
            .filter(|session| is_root_peer_session(session, &delegation_child_ids))
            .filter(|session| {
                session
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| name.eq_ignore_ascii_case(reference))
            })
            .filter_map(|session| {
                let id = session.get("id").and_then(Value::as_str)?.to_owned();
                let project = session
                    .get("projectId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Some((id, project))
            })
            .collect::<Vec<_>>();
        match matches.len() {
            0 => bail!(
                "no root session has id or name `{reference}` — call termal_list_sessions to see \
                 the available sessions and their ids"
            ),
            1 => {
                let id = matches.remove(0).0;
                if id == self.serving_session_id {
                    bail!(
                        "`{reference}` is this session — termal_send_to_session delivers to a PEER \
                         session, not to yourself"
                    );
                }
                Ok(id)
            }
            _ => {
                let listed = matches
                    .iter()
                    .map(|(id, project)| format!("{id} (project {project})"))
                    .collect::<Vec<_>>()
                    .join(", ");
                bail!(
                    "session name `{reference}` is ambiguous — matches {listed}; pass the exact sessionId"
                )
            }
        }
    }

    /// The operator's resume-paused action, or with `dry_run` its listing.
    /// Single-attempt: a real run resumes queues, so it is never replayed.
    /// It waits for the host's run budget, not the ordinary request timeout,
    /// so the per-session outcomes reach the operator.
    pub(crate) fn resume_paused_queues(&self, dry_run: bool) -> Result<Value> {
        let path = "/api/queues/resume-paused";
        let timeout = RESUME_PAUSED_CALL_TIMEOUT.max(self.request_timeout);
        self.decode_response_within(
            "POST",
            path,
            timeout,
            self.client
                .post(self.url(path))
                .timeout(timeout)
                .json(&json!({ "dryRun": dry_run }))
                .send(),
        )
    }

    pub(crate) fn tool_list_sessions(&self, _arguments: Value) -> Result<Value> {
        // Peer discovery: resolve a session by name to its id for termal_send_to_session.
        // /api/state is metadata-only (no transcripts), so this is a cheap summary read.
        let state = self.get_json("/api/state")?;
        if let Some((participants, unavailable)) = self.domain_mailbox_participants(&state)? {
            return Ok(json!({"sessions":participants,"unavailableHosts":unavailable}));
        }
        let listed = mailbox_peer_session_listing(&state, false);
        Ok(json!({ "sessions": listed }))
    }
}
