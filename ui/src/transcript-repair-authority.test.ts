import { afterEach, describe, expect, it } from "vitest";
import { TranscriptRepairAuthority } from "./transcript-repair-authority";
import { applyDeltaToSessions } from "./live-updates";
import {
  getComposerSessionSnapshotForTesting,
  resetSessionStoreForTesting,
} from "./session-store";
import type { Session } from "./types";

afterEach(resetSessionStoreForTesting);

function session(id: string): Session {
  return { id, name: id, emoji: "AI", agent: "Codex", workdir: "C:/workspace",
    model: "codex", status: "idle", preview: "", messages: [], messagesLoaded: true };
}

describe("repair demand lookup bounds", () => {
  it("does not search resident sessions for invisible repair demands", () => {
    let residentIdReads = 0;
    const count = 2048;
    const residents = Array.from({ length: count }, (_, index) => {
      const id = `hidden-${index}`;
      return Object.defineProperty(session(id), "id", {
        get() { residentIdReads += 1; return id; },
        enumerable: true,
      });
    });
    const authority = new TranscriptRepairAuthority(undefined, residents);

    for (let index = 0; index < count; index += 1) {
      expect(authority.needsTailRead(`hidden-${index}`, false)).toBe(false);
    }

    expect(residentIdReads).toBe(0);
  });

  it("retains invisible repair demand until the session becomes visible", () => {
    const initial = { ...session("local"), bodySeq: 0, bodySeqEpoch: "local-instance" };
    const authority = new TranscriptRepairAuthority(undefined, [initial]);
    authority.setServerInstance("local-instance");
    authority.adoptTail(initial);
    authority.declareLoss("lagged");
    const resident = authority.sessionsRef.current[0];

    expect(authority.needsTailRead("local", false)).toBe(false);
    expect(authority.needsTailRead("local", true)).toBe(true);
    expect(authority.needsTailRead("local", false)).toBe(false);
    expect(authority.needsTailRead("local", true)).toBe(true);
    expect(authority.sessionsRef.current[0]).toBe(resident);

    authority.adoptTail({ ...initial, bodySeq: 1 });
    expect(authority.needsTailRead("local", true)).toBe(false);
  });
});

describe("local attached-tail slice", () => {
  const text = (id: string, body: string) => ({ id, type: "text" as const,
    author: "assistant" as const, timestamp: "10:00", text: body });
  const loaded = (): Session => ({ ...session("local"), bodySeq: 0,
    bodySeqEpoch: "local-instance", sessionMutationStamp: 1,
    messages: [text("head", "Older history"), text("middle", "Middle"), text("last", "Cut")],
    messageCount: 3, messageStartIndex: 0, hasOlderHistory: false, hasNewerHistory: false });

  it("replaces a fully loaded stale suffix and retains only the id-aligned head", () => {
    const initial = loaded();
    const owner = new TranscriptRepairAuthority(undefined, [initial]);
    owner.setServerInstance("local-instance");
    const tail = { ...initial, bodySeq: 1, sessionMutationStamp: 2,
      messages: [text("middle", "Middle"), text("last", "Complete final paragraph")],
      messageStartIndex: 1, messagesLoaded: false, hasOlderHistory: true };
    owner.adoptTail(tail);
    const adopted = owner.sessionsRef.current[0];
    expect(adopted.messages).toEqual([initial.messages[0], ...tail.messages]);
    expect(adopted.messages[0]).toBe(initial.messages[0]);
    expect(adopted.messageStartIndex).toBe(0);
    expect(adopted.messagesLoaded).toBe(true);
    expect(adopted.hasOlderHistory).toBe(false);
  });

  it.each(["different-boundary", "no-overlap"])("does not retain a head with %s", boundary => {
    const initial = loaded();
    const owner = new TranscriptRepairAuthority(undefined, [initial]);
    owner.setServerInstance("local-instance");
    const tail = { ...initial, bodySeq: 1, sessionMutationStamp: 2,
      messages: [text("replacement", "Complete final paragraph")],
      messageStartIndex: boundary === "no-overlap" ? 5 : 2,
      messageCount: boundary === "no-overlap" ? 6 : 3,
      messagesLoaded: false, hasOlderHistory: true };
    owner.adoptTail(tail);
    expect(owner.sessionsRef.current[0].messages).toEqual(tail.messages);
    expect(owner.sessionsRef.current[0].messageStartIndex).toBe(tail.messageStartIndex);
    expect(owner.sessionsRef.current[0].hasOlderHistory).toBe(true);
  });

  it("keeps resident bodies visible when lagged makes the attached stream dirty", () => {
    const owner = new TranscriptRepairAuthority(undefined, [loaded()]);
    owner.setServerInstance("local-instance");
    owner.adoptTail(loaded());
    const resident = owner.sessionsRef.current[0];
    owner.declareLoss("lagged");
    expect(owner.sessionsRef.current[0].messages).toBe(resident.messages);
    expect(owner.sessionsRef.current[0].messagesLoaded).toBe(true);
  });

  it.each(["remote", "foreign-epoch", "unpaired"] as const)(
    "preserves master's fully loaded transcript on an excluded %s forced partial tail", kind => {
      const initial = { ...loaded(),
        ...(kind === "remote" ? { remoteId: "upstream" } : {}),
        bodySeqEpoch: kind === "foreign-epoch" ? "foreign-instance" : kind === "unpaired" ? undefined : "local-instance",
        bodySeq: kind === "unpaired" ? undefined : 0 };
      const owner = new TranscriptRepairAuthority(undefined, [initial]);
      owner.setServerInstance("local-instance");
      owner.adoptTail({ ...initial, sessionMutationStamp: 2,
        messages: [text("middle", "Middle"), text("last", "New excluded tail")],
        messageStartIndex: 1, messagesLoaded: false, hasOlderHistory: true }, { outcome: "partial",
          requestContext: { kind: "partialTail", revision: 1, serverInstanceId: "local-instance",
            sessionMutationStamp: 1, messageCount: 3 } });
      expect(owner.sessionsRef.current[0].messages).toBe(initial.messages);
      // Master retains the bodies but marks the changed-stamp window unloaded.
      expect(owner.sessionsRef.current[0].messagesLoaded).toBe(false);
      expect(owner.bodyCertificate("local")).toBeNull();
    });

  it.each([false, true])("invalidates replacement history proof when detached is %s", detached => {
    const owner = new TranscriptRepairAuthority(undefined, [loaded()]);
    owner.setServerInstance("local-instance");
    owner.adoptTail(loaded());
    const current = owner.sessionsRef.current[0];
    owner.commit([{ ...current, messages: [text("last", "Captured older body")],
      messageStartIndex: 2, messagesLoaded: false, hasOlderHistory: true,
      hasNewerHistory: detached }], "history");
    expect(owner.bodyCertificate("local")).toBeNull();
    expect(owner.needsTailRead("local", true)).toBe(!detached);
  });

  it("rejects older metadata at the publication gate after a newer paired read", () => {
    const owner = new TranscriptRepairAuthority(undefined, [loaded()]);
    owner.setServerInstance("local-instance");
    owner.adoptTail(loaded());
    const captured = { ...owner.sessionsRef.current[0], status: "active" as const,
      sessionMutationStamp: 11, preview: "Old preview", queuePaused: true };
    const newest = { ...captured, status: "idle" as const, sessionMutationStamp: 20,
      bodySeq: 1, preview: "Complete preview", queuePaused: false };
    owner.adoptTail(newest);
    owner.commit([captured], "metadata");
    expect(owner.sessionsRef.current[0]).toMatchObject({ status: "idle", sessionMutationStamp: 20,
      preview: "Complete preview", queuePaused: false });
  });
});

describe("transcript repair authority", () => {
  it("keeps the unpaired unhydrated reducer's known-stamp fallback on master behavior", () => {
    const initial = { ...session("a"), sessionMutationStamp: 20,
      messagesLoaded: false, messageCount: 1 };
    const authority = new TranscriptRepairAuthority(undefined, [initial]);
    authority.setServerInstance("local-instance");
    const result = applyDeltaToSessions(authority.sessionsRef.current, {
      type: "messageUpdated", revision: 2, sessionId: "a", messageId: "next",
      messageIndex: 1, messageCount: 2, sessionMutationStamp: 11, status: "active",
      preview: "Master-admitted delta", message: { id: "next", type: "text",
        author: "assistant", timestamp: "now", text: "New body" },
    });
    expect(result.kind).not.toBe("needsResync");
    if (result.kind !== "needsResync") authority.commit(result.sessions, "delta");
    expect(authority.sessionsRef.current[0]).toMatchObject({ status: "active",
      sessionMutationStamp: 11, preview: "Master-admitted delta", messageCount: 2 });
  });

  it.each([undefined, null])("admits an unknown incoming stamp %s instead of treating it as zero", stamp => {
    const initial = { ...session("a"), sessionMutationStamp: 1,
      bodySeq: 0, bodySeqEpoch: "local-instance" };
    const authority = new TranscriptRepairAuthority(undefined, [initial]);
    authority.setServerInstance("local-instance");
    authority.adoptTail(initial);
    authority.adoptSummaries([{ ...initial, messageCount: 0, queuePaused: false,
      status: "active", preview: "New unstamped snapshot", sessionMutationStamp: stamp }]);
    expect(authority.sessionsRef.current[0]).toMatchObject({ status: "active",
      preview: "New unstamped snapshot", sessionMutationStamp: stamp });
  });

  it.each(["never-paired", "remote", "foreign-epoch"] as const)("keeps master metadata admission for %s", kind => {
    const initial = { ...session("a"), sessionMutationStamp: 20,
      ...(kind === "remote" ? { remoteId: "upstream" } : {}),
      bodySeq: 0, bodySeqEpoch: kind === "foreign-epoch" ? "upstream-instance" : "local-instance" };
    const authority = new TranscriptRepairAuthority(undefined, [initial]);
    authority.setServerInstance("local-instance");
    if (kind !== "never-paired") authority.adoptCreatedSession(initial);
    authority.adoptSummaries([{ ...initial, messageCount: 0, queuePaused: false,
      status: "active", sessionMutationStamp: 11 }]);
    expect(authority.sessionsRef.current[0]).toMatchObject({ status: "active", sessionMutationStamp: 11 });
  });

  it.each(["legacy", "certified", "lost"] as const)("keeps the resident list reference for an unchanged %s publication", state => {
    const initial = [session("a"), session("b")];
    if (state !== "legacy") {
      initial[0] = { ...initial[0], bodySeq: 1, bodySeqEpoch: "local-instance" };
    }
    const authority = new TranscriptRepairAuthority(undefined, initial);
    authority.setServerInstance("local-instance");
    if (state !== "legacy") authority.adoptTail(initial[0]);
    if (state === "lost") authority.declareLoss("lagged");
    const resident = authority.sessionsRef.current;
    expect(authority.commit(resident, "metadata")).toBe(resident);
    const supplied = [...resident];
    expect(authority.commit(supplied, "delta")).toBe(supplied);
    const renamed = authority.commit([{ ...resident[0], name: "Renamed" }, resident[1]], "metadata");
    expect(renamed).not.toBe(resident);
    expect(renamed[0].name).toBe("Renamed");
    expect(renamed[1]).toBe(resident[1]);
  });

  it.each(["local", "remote"] as const)(
    "clears a detached historical window and composer prompt history on an admitted empty projection (%s)",
    (kind) => {
      const userPrompt = {
        id: "u1",
        type: "text" as const,
        author: "you" as const,
        timestamp: "10:00",
        text: "Discarded prompt",
      };
      const assistantReply = {
        id: "a1",
        type: "text" as const,
        author: "assistant" as const,
        timestamp: "10:01",
        text: "Discarded reply",
      };
      const detached: Session = {
        ...session("codex-1"),
        ...(kind === "remote" ? { remoteId: "upstream" } : {}),
        bodySeqEpoch: kind === "local" ? "local-instance" : undefined,
        bodySeq: kind === "local" ? 0 : undefined,
        sessionMutationStamp: 1,
        messageCount: 4,
        messageStartIndex: 0,
        messagesLoaded: false,
        hasOlderHistory: true,
        hasNewerHistory: true,
        messages: [userPrompt, assistantReply],
        promptHistory: ["Discarded prompt"],
      };
      const owner = new TranscriptRepairAuthority(
        {
          publish: (next) => {
            next();
          },
          drafts: () => ({}),
          attachments: () => ({}),
        },
        [],
      );
      owner.setServerInstance("local-instance");
      owner.commit([detached], "history");
      owner.publish();
      expect(getComposerSessionSnapshotForTesting("codex-1")?.promptHistory).toEqual([
        "Discarded prompt",
      ]);

      // Empty rollback StateResponse summary updates messageCount to 0, then
      // the follow-up targeted GET returns an admitted fully-loaded empty cut.
      owner.adoptSummaries([
        {
          ...detached,
          messageCount: 0,
          queuePaused: false,
          sessionMutationStamp: 2,
        },
      ]);
      const adopted = owner.adoptTail(
        {
          ...detached,
          bodySeq: kind === "local" ? 1 : undefined,
          sessionMutationStamp: 2,
          messageCount: 0,
          messageStartIndex: 0,
          messagesLoaded: true,
          hasOlderHistory: false,
          hasNewerHistory: false,
          messages: [],
          promptHistory: [],
        },
        {
          outcome: "adopted",
          requestContext: {
            kind: "sessionTail",
            revision: 2,
            serverInstanceId: "local-instance",
            sessionMutationStamp: 2,
            messageCount: 0,
          },
        },
      );
      expect(adopted).not.toBeNull();
      owner.publish();

      const after = owner.sessionsRef.current[0];
      expect(after.messages).toEqual([]);
      expect(after.messageCount).toBe(0);
      expect(after.messageStartIndex).toBe(0);
      expect(after.messagesLoaded).toBe(true);
      expect(after.hasOlderHistory).toBe(false);
      expect(after.hasNewerHistory).toBe(false);
      expect(after.promptHistory).toEqual([]);
      expect(getComposerSessionSnapshotForTesting("codex-1")?.promptHistory).toEqual([]);
      if (kind === "local") {
        expect(owner.bodyCertificate("codex-1")?.appliedSeq).toBe(1);
      }
    },
  );

  it.each([
    {
      label: "partial outcome",
      outcome: "partial" as const,
      patch: {
        messageCount: 0,
        messagesLoaded: true,
        hasOlderHistory: false,
        hasNewerHistory: false,
      },
    },
    {
      label: "unloaded empty payload",
      outcome: "adopted" as const,
      patch: {
        messageCount: 0,
        messagesLoaded: false,
        hasOlderHistory: false,
        hasNewerHistory: false,
      },
    },
    {
      label: "non-zero messageCount",
      outcome: "adopted" as const,
      patch: {
        messageCount: 2,
        messagesLoaded: true,
        hasOlderHistory: false,
        hasNewerHistory: false,
      },
    },
    {
      label: "hasOlderHistory still true",
      outcome: "adopted" as const,
      patch: {
        messageCount: 0,
        messagesLoaded: true,
        hasOlderHistory: true,
        hasNewerHistory: false,
      },
    },
    {
      label: "hasNewerHistory still true",
      outcome: "adopted" as const,
      patch: {
        messageCount: 0,
        messagesLoaded: true,
        hasOlderHistory: false,
        hasNewerHistory: true,
      },
    },
  ])(
    "preserves a detached historical window when an empty tail response is $label",
    ({ outcome, patch }) => {
      const userPrompt = {
        id: "u1",
        type: "text" as const,
        author: "you" as const,
        timestamp: "10:00",
        text: "Historical prompt",
      };
      const detached: Session = {
        ...session("codex-2"),
        bodySeqEpoch: "local-instance",
        bodySeq: 0,
        sessionMutationStamp: 1,
        messageCount: 4,
        messageStartIndex: 1,
        messagesLoaded: false,
        hasOlderHistory: true,
        hasNewerHistory: true,
        messages: [userPrompt],
        promptHistory: ["Historical prompt"],
      };
      const owner = new TranscriptRepairAuthority(
        {
          publish: (next) => {
            next();
          },
          drafts: () => ({}),
          attachments: () => ({}),
        },
        [],
      );
      owner.setServerInstance("local-instance");
      owner.commit([detached], "history");
      owner.publish();

      owner.adoptTail(
        {
          ...detached,
          bodySeq: 1,
          sessionMutationStamp: 2,
          messageStartIndex: 0,
          messages: [],
          promptHistory: [],
          ...patch,
        },
        {
          outcome,
          requestContext: {
            kind: outcome === "partial" ? "partialTail" : "sessionTail",
            revision: 2,
            serverInstanceId: "local-instance",
            sessionMutationStamp: 1,
            messageCount: 4,
          },
        },
      );
      owner.publish();

      const after = owner.sessionsRef.current[0];
      expect(after.messages).toEqual([userPrompt]);
      expect(after.hasNewerHistory).toBe(true);
      expect(after.messagesLoaded).toBe(false);
    },
  );
});
