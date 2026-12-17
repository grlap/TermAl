// The tools this server lists: the review-result tool's names and
// description, the write-policy input schema, the full `tools/list`
// result and the test-run wait definition. Does not own the definitions
// that live with their tools (federation.rs here; the acceptance,
// source-root and named-root-release tools and the mailbox test-request
// schema outside this module), the compact form (compact_tools.rs) or
// the per-caller filter (caller.rs). New file, split from delegation_mcp.rs.

use crate::acceptance::{
    TERMAL_EVALUATE_ACCEPTANCE_TOOL_NAME, TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_NAME,
    acceptance_evaluation_replay_tool_definition, acceptance_evaluation_request_tool_definition,
    acceptance_evaluation_submit_tool_definition, acceptance_evidence_read_tool_definition,
};
use crate::coordination::instructions::TERMAL_MAILBOX_GUIDANCE;
use crate::delegation_mcp::federation::federation_status_tool_definition;
use crate::delegation_mcp::named_root_release::named_root_release_tool_definition;
use crate::delegation_mcp::source_root::source_root_tool_definition;
use crate::delegation_mcp::timeouts::termal_delegation_mcp_codex_tool_timeout_secs;
use crate::mailbox_test_request::mailbox_test_request_input_schema;
use serde_json::{Value, json};

pub(crate) const TERMAL_SUBMIT_REVIEW_RESULT_TOOL_NAME: &str = "termal_submit_review_result";
pub(crate) const TERMAL_SUBMIT_REVIEW_RESULT_QUALIFIED_TOOL_NAME: &str =
    "mcp__termal-delegation__termal_submit_review_result";
pub(crate) const TERMAL_SUBMIT_REVIEW_RESULT_TOOL_DESCRIPTION: &str = "Submit the current delegated review result through TermAl's strict, durable mailbox protocol. TermAl derives identity, parent routing, topic, and idempotency. The backend accepts only current reviewer children and validates the complete payload before storing it.";

fn delegation_write_policy_input_schema() -> Value {
    // Moonshot's schema canonicalizer preserves anyOf and enum. The required,
    // distinct kind values make the alternatives mutually exclusive.
    json!({
        "description": "Worker mode requires isolatedWorktree and starts from committed base (default HEAD), without copying parent dirt. Other modes retain their existing workspace behavior. sharedWorktree is deferred. OpenCode rejects readOnly.",
        "anyOf": [
            {
                "type": "object",
                "required": ["kind"],
                "additionalProperties": false,
                "properties": {
                    "kind": { "type": "string", "enum": ["readOnly"] }
                }
            },
            {
                "type": "object",
                "required": ["kind", "ownedPaths"],
                "additionalProperties": false,
                "properties": {
                    "kind": { "type": "string", "enum": ["sharedWorktree"] },
                    "ownedPaths": {
                        "type": "array",
                        "minItems": 1,
                        "items": { "type": "string" }
                    }
                }
            },
            {
                "type": "object",
                "required": ["kind", "ownedPaths"],
                "additionalProperties": false,
                "properties": {
                    "kind": { "type": "string", "enum": ["isolatedWorktree"] },
                    "ownedPaths": {
                        "type": "array",
                        "minItems": 1,
                        "description": "For Workers these are advisory task/review hints, not enforced path ownership or containment.",
                        "items": { "type": "string" }
                    },
                    "worktreePath": { "type": ["string", "null"] },
                    "base": {
                        "type": ["string", "null"],
                        "description": "Worker-only Git ref or commit, default HEAD. Resolved once to an unambiguous commit stored as baseRevision."
                    }
                }
            }
        ]
    })
}

pub(crate) fn mcp_tools_list_result() -> Value {
    let write_policy_input_schema = delegation_write_policy_input_schema();
    let mut result = json!({
        "tools": [
            {
                "name": "termal_spawn_session",
                "description": "Create a TermAl child delegation under the current parent session. Returns compact metadata, delegationId and childSessionId by default; includeSession:true opts into the full response. Single-line prompts matching a known slash command are resolved before spawning. Mode defaults to reviewer when omitted, and reviewer mode supports only Claude, Codex or Kimi. Cursor and Gemini callers should pass explorer instead. OpenCode callers should pass explorer or worker together with isolatedWorktree because OpenCode does not support writePolicy readOnly.",
                "inputSchema": {
                    "type": "object",
                    "required": ["prompt"],
                    "properties": {
                        "prompt": {
                            "type": "string",
                            "description": "Task prompt. Single-line known slash commands are resolved with delegation intent before spawning."
                        },
                        "title": { "type": "string" },
                        "cwd": {
                            "type": "string",
                            "description": "Working directory for the spawned session. For single-line known slash-command prompts, cwd also scopes command resolution."
                        },
                        "agent": {
                            "type": "string",
                            "enum": ["Codex", "Claude", "Cursor", "Gemini", "OpenCode", "Kimi"],
                            "description": "Reviewer mode requires Claude, Codex or Kimi. Use explorer for Cursor or Gemini; use explorer or worker with isolatedWorktree for OpenCode."
                        },
                        "model": { "type": "string" },
                        "mode": {
                            "type": "string",
                            "enum": ["reviewer", "explorer", "worker"],
                            "description": "Defaults to reviewer when omitted. Reviewer mode requires Claude, Codex or Kimi; other ACP agents should pass explorer for inspection. Worker mode requires isolatedWorktree and starts a writable child at writePolicy.base (default HEAD); workspace separation is not containment."
                        },
                        "writePolicy": write_policy_input_schema,
                        "includeSession": {
                            "type": "boolean",
                            "default": false,
                            "description": "Return the full session and delegation response, including prompt copies. By default only compact metadata, ids and a short preview are returned."
                        }
                    }
                }
            },
            {
                "name": "termal_list_delegations",
                "description": "List compact metadata for every delegation owned by the current parent session. Use this to recover exact delegationId and childSessionId values after a spawn result or conversation context was truncated; the recovered ids can be passed directly to status, result, cancel, follow-up, wait, or resume tools. Same-title delegations remain separate. Takes no arguments.",
                "inputSchema": {
                    "type": "object",
                    "properties": {}
                }
            },
            {
                "name": "termal_get_session_status",
                "description": "Get a parent-scoped TermAl delegation status.",
                "inputSchema": {
                    "type": "object",
                    "required": ["delegationId"],
                    "properties": { "delegationId": { "type": "string" } }
                }
            },
            {
                "name": "termal_get_session_result",
                "description": "Get the current parent-scoped delegation result by default, or an immutable retained reviewer result with submissionAttempt. Worker results include the host-recorded base/worktree and child-reported handoff/test Notes; command statuses and child claims are not host-recorded verification. An actual native root of the original review project can read an exact submissionAttempt plus resultId as itself, without a parent grant or outage detection. This exact read is pure and nonexclusive; children, hidden/removed sessions, proxies and foreign-project roots gain no access. Legacy records without a provable original project return project_basis_missing. For authoritative untruncated child output, use outputOffset/outputLimit (256-8192 bytes), pinning the same submissionAttempt/resultId on every page. Worker workerOutputUnavailable:true means attribution is unavailable: output pages return only the summary with summaryFallback:true; inspect the child transcript separately, not this output route, for unattributed retained prose. Explorer/Worker originalOutputUnavailable:true means the original child transcript is unavailable on the host (for example, after child deletion), so output pages can return only the summary fallback with summaryFallback:true. Pending, missing, invalid and superseded states stay explicit; original results do not certify later inputs. This grants no child control, submission, gate credit or landing authority. Export each attempt to distinct immutable artifacts before follow-up.",
                "inputSchema": {
                    "type": "object",
                    "required": ["delegationId"],
                    "properties": {
                        "delegationId": { "type": "string" },
                        "submissionAttempt": {
                            "type": "integer", "minimum": 1, "maximum": u32::MAX,
                            "description": "Explicit retained reviewer submission attempt; omitted selects the current attempt."
                        },
                        "resultId": {
                            "type": "string",
                            "description": "Pin the immutable result identity returned with submissionAttempt; prevents mixed output pages."
                        },
                        "outputOffset": {
                            "type": "integer",
                            "minimum": 0,
                            "description": "Byte offset for an untruncated output page. Supplying this switches the tool from the compact packet to paged full output."
                        },
                        "outputLimit": {
                            "type": "integer",
                            "minimum": 256,
                            "maximum": 8192,
                            "description": "Maximum UTF-8 bytes in this full-output page (default 4096)."
                        }
                    }
                }
            },
            {
                "name": "termal_cancel_session",
                "description": "Cancel a parent-scoped TermAl delegation.",
                "inputSchema": {
                    "type": "object",
                    "required": ["delegationId"],
                    "properties": { "delegationId": { "type": "string" } }
                }
            },
            {
                "name": "termal_wait_delegations",
                "description": format!(
                    "Synchronously poll parent-scoped delegations until any/all are terminal or held, or timeout. A held child ends the wait with waitOutcome attentionRequired; it has not completed and has no result. A Codex caller is cut off after {} seconds, the delegation server's tool timeout, which covers the default wait on one delegation; a longer call gets Codex's error instead of the wait's answer, while the wait still runs here and holds this server's later calls, which Codex may cut while they wait though they still run: ask for a shorter timeoutMs, or schedule termal_resume_after_delegations instead of a long wait.",
                    termal_delegation_mcp_codex_tool_timeout_secs()
                ),
                "inputSchema": {
                    "type": "object",
                    "required": ["delegationIds"],
                    "properties": {
                        "delegationIds": { "type": "array", "items": { "type": "string" } },
                        "mode": { "type": "string", "enum": ["all", "any"] },
                        "pollIntervalMs": { "type": "integer" },
                        "timeoutMs": { "type": "integer" }
                    }
                }
            },
            {
                "name": "termal_resume_after_delegations",
                "description": "Schedule a durable TermAl backend resume wait for parent-scoped delegations. It wakes the parent once when all (mode all) or one (mode any) of them are terminal or held. A held child is reported with waitOutcome attentionRequired, its reason and supported actions; it has not completed, and a new wait is needed for its result after resuming it.",
                "inputSchema": {
                    "type": "object",
                    "required": ["delegationIds"],
                    "properties": {
                        "delegationIds": { "type": "array", "items": { "type": "string" } },
                        "mode": { "type": "string", "enum": ["all", "any"] },
                        "title": { "type": "string" }
                    }
                }
            },
            {
                "name": "termal_followup_session",
                "description": "Resume a COMPLETED parent-scoped TermAl delegation with a follow-up message. Fails if the delegation is still running (wait via termal_resume_after_delegations first) or if its child session was removed.",
                "inputSchema": {
                    "type": "object",
                    "required": ["delegationId", "message"],
                    "properties": {
                        "delegationId": { "type": "string" },
                        "message": { "type": "string" }
                    }
                }
            },
            {
                "name": TERMAL_SUBMIT_REVIEW_RESULT_TOOL_NAME,
                "description": TERMAL_SUBMIT_REVIEW_RESULT_TOOL_DESCRIPTION,
                "annotations": {
                    "title": "Submit delegated review result",
                    "readOnlyHint": false,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": false
                },
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["schemaVersion", "status", "summary", "findings", "commandsRun", "filesInspected", "notes", "suggestedTrackerUpdates"],
                    "properties": {
                        "schemaVersion": { "type": "integer", "const": 1 },
                        "status": { "type": "string", "enum": ["completed", "failed"] },
                        "summary": { "type": "string", "minLength": 1 },
                        "findings": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["severity", "message"],
                                "properties": {
                                    "severity": { "type": "string", "enum": ["Critical", "High", "Medium", "Low", "Note"] },
                                    "file": { "type": "string" },
                                    "line": { "type": "integer", "minimum": 1 },
                                    "message": { "type": "string", "minLength": 1 }
                                }
                            }
                        },
                        "commandsRun": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["command", "status"],
                                "properties": {
                                    "command": { "type": "string", "minLength": 1 },
                                    "status": { "type": "string", "enum": ["success", "error"] }
                                }
                            }
                        },
                        "filesInspected": { "type": "array", "items": { "type": "string", "minLength": 1 } },
                        "notes": { "type": "array", "items": { "type": "string", "minLength": 1 } },
                        "suggestedTrackerUpdates": { "type": "array", "items": { "type": "string", "minLength": 1 } }
                    }
                }
            },
            {
                "name": "termal_send_to_session",
                "description": "Durably append a routine message to the neutral mailbox shared with another root-level TermAl session, then best-effort wake that peer with metadata only. `sessionId` accepts an exact principal id or a listed session name. In domain mode, unprefixed display names are refused before saving with the listed native target when available, otherwise an explicit domain-only remedy that does not promise a native wake. Explicit domain aliases use name:<literal> or host:<host label or UUID>::<local name>; the list returns a usable native spelling or canonical domain id. On a satellite, local rows use bare ids, its configured central uses host:UUID::native-session-id, and other hosts use canonical domain ids. For ordinary remote native delivery, use host:<host UUID>::<native session-id> from the listed name: the backend proves that exact native root over the qualified pair and uses its existing native mailbox relay. Ordinary native mail and wakes use the enrolled, non-revoked, non-quarantined authenticated pair; they need no verification report or activation and grant no executor placement. Bare session ids are local-only; a UI proxy cannot initiate a remote send. Canonical domain principal ids keep domain routing and its separate wake-authority contract. Bare known-host-qualified forms are refused. Prefer an exact id for sustained traffic because names require peer discovery. `idempotencyKey` is required and sender-scoped: retrying the same intent returns the original message and dispatch outcome with duplicate=true; reusing it for different content conflicts. If transport fails before a receipt arrives, the append outcome is unknown: retry the exact same intent and key. Receipt `notificationDisposition` is the wake status AT SEND TIME and never changes; it is not current status. A receipt means the message is saved for the recipient, not delivered or read; `durableButNotWoken` means only that the wake was unconfirmed when sent, so do not resend on the receipt alone. `receiptNote` says this in one plain line naming the current-status read: termal_read_mailbox_message with this receipt's exact returned messageId. `senderProcessedThrough` is the sender's resulting durable cursor snapshot; `senderCursorAdvanced` says whether this append advanced it. A fresh send advances only over its own message when the cursor already sat immediately before it, never skipping unread inbound messages. A duplicate returns the current cursor snapshot and senderCursorAdvanced=false. Legacy numeric clients may use that snapshot for CAS; receipt acknowledgements keep the read receipt unchanged. The durable body is fetched through termal_read_mailbox. FIRE-AND-FORGET — there is no reply to await.",
                "inputSchema": {
                    "type": "object",
                    "required": ["sessionId", "message", "idempotencyKey"],
                    "properties": {
                        "sessionId": { "type": "string", "description": "Exact TermAl/domain principal id, listed session name, or typed federation mailbox-reference handle. In domain mode, unprefixed display names are refused before saving with the listed native target when available, otherwise an explicit domain-only remedy that does not promise a native wake. Explicit domain aliases use name:<literal> or host:<host label or UUID>::<local name>; host:<host UUID>::<native session-id> selects the exact remote native root through the authenticated native relay, with no display-name fallback or per-session manual join. Use the listed form for its documented native or domain delivery; bare session ids always select local roots. Canonical domain ids retain domain delivery. Bare known-host-qualified names are refused. Prefer the exact sessionId for automation. The mailbox-reference- prefix is reserved for handles, which require fresh resolution and never grant executor access." },
                        "message": { "type": "string" },
                        "idempotencyKey": { "type": "string", "maxLength": 256 },
                        "topic": { "type": "string" },
                        "stateStamp": { "type": "string" },
                        "testRequest": mailbox_test_request_input_schema(),
                        "class": {
                            "type": "string",
                            "enum": ["routine"],
                            "description": "Foundation mailboxes support routine delivery only. STOP/urgent delivery is intentionally inactive."
                        }
                    }
                }
            },
            {
                "name": "termal_list_sessions",
                "description": "List root-level sessions for termal_send_to_session. For ordinary remote native delivery, use the returned host:<host UUID>::<native session-id> name; sessionId retains the canonical domain principal for domain operations. In domain mode, name is a bare local native id, a usable host:<host UUID>::<native session-id> target, or an exact canonical domain id. If a satellite cannot reach its authenticated central directory, only local native roots are listed: name is the bare id and localName preserves the friendly label; global aliases remain unavailable. hostId and localSessionId are the exact host/native components; localName and hostName preserve friendly names. role reports the optional descriptive session role (local or federated) when set, or null when unset. agent, status, workdir, preview and projectId come from an exact existing session summary; unavailable or ambiguous metadata is null. These fields describe the summary and grant no routing or wake authority. The send backend proves exact native pairs over the qualified host link; they never fall back to names or require a manual session binding. Ordinary native mail and wakes require the enrolled authenticated pair, without a verification report or activation; execution authority stays separate. Explicit name:<literal> selects a literal domain name; bare known-host-qualified spellings are refused. Outside domain mode, name remains the local session display name. Excludes delegation-child sessions. Takes no arguments.",
                "inputSchema": {
                    "type": "object",
                    "properties": {}
                }
            },
            {
                "name": "termal_list_mailboxes",
                "description": "List durable neutral mailboxes for discovery, including participants, latest sequence, and this session's unread count. Takes no arguments. Listing is not required before reading a known mailbox id: call termal_read_mailbox with afterSequence omitted, process the bodies, then acknowledge using the returned cursor snapshot.",
                "inputSchema": {
                    "type": "object",
                    "properties": {}
                }
            },
            {
                "name": "termal_read_mailbox",
                "description": "Read a FIFO page without acknowledging it. Omit afterSequence to start at the durable cursor. Returns messages (including own sends): incoming bodies in full, own sends as headers with bodyOmitted:true; fetch an omitted body by id using termal_read_mailbox_message. Own headers still belong to the receipt page and must be processed before acknowledgement. Returns receipt, hasMore, nextAfterSequence and cursor metadata. Save receipt and acknowledge it unchanged only after processing the entire page, even if you send a reply meanwhile. Empty pages have no receipt. Process/ack pages in order; explicit afterSequence may replay history but cannot authorize skipping earlier visible messages. The server records issuance, not proof of reading or understanding. Legacy numeric clients remain supported with issuance validation; pre-upgrade reads may need repeating. A fresh receipt ACK also advances the cursor past contiguous own sends appended immediately after that page without skipping unread inbound mail (keeping the exact receipt boundary for continuation coverage); if inbound mail arrived before your reply or more mail remains, read from the durable cursor. Numeric ACK through an unissued reply still returns 409. The bridge sets issueReceipt itself; UI previews and old bridge binaries without that flag do not issue pages. Upgrade/restart an old bridge or use the current CLI; repeating its preview cannot repair missing issuance. A domain receiptPending page is readable but receipt=null grants no ACK or noContinuation authority. Repeat the identical read to resolve its bridge-owned key; readKeyExpired requires a fresh logical read.",
                "inputSchema": {
                    "type": "object",
                    "required": ["mailboxId"],
                    "properties": {
                        "mailboxId": { "type": "string" },
                        "afterSequence": { "type": "integer", "minimum": 0 },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 200 }
                    }
                }
            },
            {
                "name": "termal_read_mailbox_message",
                "description": "Fetch one exact durable mailbox message by receipt messageId, with its CURRENT status as of the read, unlike the send receipt's `notificationDisposition`, which is the wake status AT SEND TIME. `currentStatus` is observed at `observedAt` by the mailbox's home: `notificationState` (the stored wake state), `recipientAcknowledged` (the recipient's own cursor has reached this message; the sender's never counts), and a plain-language `summary` that opens \"As of <observedAt>:\". For native relay, `relayProgress` separately reports home-confirmed queue admission and a timestamped target observation: recorded queue admission, recorded provider handoff, current queue membership, observed session holds and supported recovery. Target progress can be explicitly unavailable while the authoritative home read succeeds. Queue admission is not provider delivery; a recorded handoff is not completed work. An acknowledgement is the recipient's protocol acknowledgement, not proof the content was acted on, and a message can be acknowledged without any wake. When a remote mailbox home cannot answer, the call fails with `current status unavailable`, which says nothing about delivery; no stale state is substituted. The caller must be a current participant. This exact lookup issues no page receipt, moves no cursor and wakes nobody; range-read before acknowledging.",
                "inputSchema": {
                    "type": "object",
                    "required": ["messageId"],
                    "properties": {
                        "messageId": { "type": "string" }
                    }
                }
            },
            {
                "name": "termal_acknowledge_mailbox",
                "description": "After processing an entire read page, acknowledge with mailboxId and its unchanged receipt. Do not also send numeric boundaries. Receipts are participant/mailbox-bound, durable and safe to retry, even if sending or another acknowledgement advanced the cursor. A fresh receipt ACK also advances the cursor past contiguous own sends immediately following that page without skipping unread inbound mail. A later page cannot skip an earlier unacknowledged visible page. On a gap, read from the current cursor and process that page first. Legacy expectedProcessedThrough/processedThrough remains a forward-only compare-and-swap, but every newly acknowledged visible message must have recorded issuance; on rejection, re-read. Neither path proves comprehension. ACK alone never suppresses a queued wake. For standalone local mailboxes, a full same-later-active-turn read and receipt ACK through its boundary, with no unread mail, is independent host coverage. Optional noContinuation:true on a local receipt ACK explicitly declares that all work through that exact mailbox receipt boundary is handled; use only after required replies and with no next-turn work owed. Later messages re-arm the wake. Numeric ACK cannot carry the declaration. For native relay and central-domain mailboxes, acknowledge the unchanged receipt without noContinuation and keep the owed continuation. Successful standalone declarations are durably audited, while coverage evidence is process-local and is lost on restart; retained, durability-held, Stopped or paused work stays protected.",
                "inputSchema": {
                    "type": "object",
                    "required": ["mailboxId"],
                    "properties": {
                        "mailboxId": { "type": "string" },
                        "receipt": { "type": "string", "minLength": 1 },
                        "noContinuation": { "type": "boolean", "default": false },
                        "expectedProcessedThrough": { "type": "integer", "minimum": 0 },
                        "processedThrough": { "type": "integer", "minimum": 0 }
                    }
                }
            },
            {
                "name": "termal_board_list",
                "description": "List this project's coordination board: small versioned JSON facts (LEVEL state — durable truth peers read at their own pace), the complement of mailbox messages (EDGE events that wake sessions). Board writes never wake anyone. Response carries the scope `generation` (bumps on every successful write); pass it back as `knownGeneration` on a later first-page call for a cheap unchanged short-circuit, or as `snapshotGeneration` with `afterKey` to continue pagination (a mutation between pages returns 409 — restart). Entries are sorted by key; deleted keys never appear.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "afterKey": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                        "snapshotGeneration": { "type": "integer", "minimum": 0 },
                        "knownGeneration": { "type": "integer", "minimum": 0 }
                    }
                }
            },
            {
                "name": "termal_board_get",
                "description": "Fetch one coordination board key's current head: value, per-key `revision` (CAS token for termal_board_set), `updatedAtGeneration` (scope generation when this key was last written), current whole-scope `scopeGeneration`, author, and `stateStamp`. Pass only `scopeGeneration` as knownGeneration for a later first-page list probe. Deleted or never-created keys return 404; a 404/409 `detail` may include the tombstone's revision, which is the deliberate-restore CAS token.",
                "inputSchema": {
                    "type": "object",
                    "required": ["key"],
                    "properties": {
                        "key": { "type": "string" }
                    }
                }
            },
            {
                "name": "termal_board_set",
                "description": "Create, update, or delete one coordination board key with compare-and-swap. `expectedRevision` 0 = create-only (key must never have existed; a tombstoned key 409s with its revision in `detail` — re-set AT that revision to consciously restore). Otherwise pass the exact current revision from get/list. Provide `value` (any JSON <=4KiB canonical, `null` is a real value) to set, or `delete: true` with NO value to delete (deletes need expectedRevision >= 1). `idempotencyKey` is required and author-scoped: retrying the same intent returns the original receipt with `duplicate: true`; reusing it for different content 409s. Writes NEVER wake peers — send a mailbox message if the change needs someone's attention now. Keys: 1-8 dotted segments, lowercase alphanumeric start, `_`/`-` allowed after (e.g. `activity.rust-suite`).",
                "inputSchema": {
                    "type": "object",
                    "required": ["key", "expectedRevision", "idempotencyKey"],
                    "properties": {
                        "key": { "type": "string" },
                        "value": {},
                        "delete": { "type": "boolean" },
                        "expectedRevision": { "type": "integer", "minimum": 0 },
                        "idempotencyKey": { "type": "string" },
                        "stateStamp": { "type": "string" }
                    }
                }
            }
        ]
    });
    // Spliced in rather than written above: that literal already sits at the
    // `json!` recursion limit, and these definitions belong to their module.
    insert_mcp_tool_after(
        &mut result,
        "termal_list_sessions",
        federation_status_tool_definition(),
    );
    insert_mcp_tool_after(
        &mut result,
        "termal_followup_session",
        acceptance_evaluation_request_tool_definition(),
    );
    insert_mcp_tool_after(
        &mut result,
        TERMAL_EVALUATE_ACCEPTANCE_TOOL_NAME,
        acceptance_evaluation_replay_tool_definition(),
    );
    insert_mcp_tool_after(
        &mut result,
        "termal_cancel_session",
        json!({
            "name": "termal_resume_session",
            "description": "Resume a HELD parent-scoped TermAl delegation: retry its retained prompt through a fresh admission. Allowed only when the delegation's hold lists the resume action; a hold whose delivery is unknown or that was stopped offers only cancel. The answer reports the delegation afterwards (queued while admitting, running, or held again).",
            "inputSchema": {
                "type": "object",
                "required": ["delegationId"],
                "properties": { "delegationId": { "type": "string" } }
            }
        }),
    );
    insert_mcp_tool_after(
        &mut result,
        TERMAL_SUBMIT_REVIEW_RESULT_TOOL_NAME,
        acceptance_evaluation_submit_tool_definition(),
    );
    insert_mcp_tool_after(
        &mut result,
        TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_NAME,
        acceptance_evidence_read_tool_definition(),
    );
    insert_mcp_tool_after(
        &mut result,
        "termal_resume_after_delegations",
        test_run_wait_tool_definition(),
    );
    insert_mcp_tool_after(
        &mut result,
        "termal_resume_after_test_runs",
        source_root_tool_definition(),
    );
    insert_mcp_tool_after(
        &mut result,
        "termal_name_source_root",
        named_root_release_tool_definition(),
    );
    // Keep one bootstrap body in tools/list; the other mailbox entry points
    // point to the read tool while retaining their tool-specific contracts.
    for tool in result["tools"]
        .as_array_mut()
        .expect("static MCP tools array")
    {
        if matches!(
            tool["name"].as_str(),
            Some(
                "termal_read_mailbox"
                    | "termal_send_to_session"
                    | "termal_list_mailboxes"
                    | "termal_acknowledge_mailbox"
            )
        ) {
            let protocol = if tool["name"] == "termal_read_mailbox" {
                TERMAL_MAILBOX_GUIDANCE
            } else {
                "Protocol: see termal_read_mailbox description"
            };
            tool["description"] = json!(format!(
                "{}\n\n{protocol}",
                tool["description"]
                    .as_str()
                    .expect("static tool description")
            ));
        }
    }
    result
}

/// `termal_resume_after_test_runs` (docs/features/test-runs.md, run waits).
fn test_run_wait_tool_definition() -> Value {
    json!({
        "name": "termal_resume_after_test_runs",
        "description": "Schedule a durable TermAl backend resume wait for test-launcher runs in this session's project (1 to 16 references, from RUN or STARTED). Bare run ids are local; host:<origin host UUID>::<native run id> observes an explicitly remote run through the authenticated native relay and matching validated logical project scope. Remote paths are never indexed locally. Missing or Unknown native facts remain pending; observed remote results grant no verification credit. Keep --notify END mail as the older-host/delivery fallback. End your turn after registration; TermAl resumes this session once when the wait settles. Local index lag uses one forced rescan.",
        "inputSchema": {
            "type": "object",
            "required": ["runIds"],
            "properties": {
                "runIds": { "type": "array", "items": { "type": "string" } },
                "mode": { "type": "string", "enum": ["all", "any"] },
                "title": { "type": "string" }
            }
        }
    })
}

fn insert_mcp_tool_after(result: &mut Value, after_name: &str, tool: Value) {
    let tools = result["tools"]
        .as_array_mut()
        .expect("static MCP tools array");
    let index = tools
        .iter()
        .position(|candidate| candidate["name"] == after_name)
        .expect("static MCP tool anchor");
    tools.insert(index + 1, tool);
}
