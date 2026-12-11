// Owns the display timers for temporary notices in the conversation.
import { useCallback, useLayoutEffect, useMemo, useRef, useState } from "react";

const SHOW_DELAY_MS = 5000;
const MINIMUM_VISIBLE_MS = 4000;

type Visibility<T> = { observation: object } & (
  | { phase: "pending" }
  // The show delay elapsed; a visible row may still be waiting for space.
  | { phase: "ready" }
  | { phase: "holding"; lastValue: T }
  // The minimum hold elapsed; release when the active status disappears.
  | { phase: "visible" }
);

type NoticeTimer = { id: number; observation: object; phase: "pending" | "holding" };

// The caller owns the session boundary and passes keys for logical notices,
// independent of changing labels, progress details, or snapshot identity.
export function useTemporaryConversationNotices<T>(
  active: ReadonlyMap<string, T>,
  { canDisplay = true, limit = Infinity }: { canDisplay?: boolean; limit?: number } = {},
) {
  const [visibility, setVisibility] = useState<ReadonlyMap<string, Visibility<T>>>(
    () => new Map(),
  );
  const timers = useRef(new Map<string, NoticeTimer>());
  const displayed = useMemo(() => {
    const notices = new Map<string, T>();
    if (!canDisplay) return notices;
    for (const [key, entry] of visibility) {
      if (notices.size >= limit) break;
      if (entry.phase !== "pending" && active.has(key)) {
        notices.set(key, active.get(key)!);
      } else if (entry.phase === "holding") {
        notices.set(key, entry.lastValue);
      }
    }
    return notices;
  }, [active, canDisplay, limit, visibility]);

  useLayoutEffect(() => {
    const scheduled = timers.current;
    return () => {
      for (const timer of scheduled.values()) window.clearTimeout(timer.id);
      scheduled.clear();
    };
  }, []);

  useLayoutEffect(() => {
    const scheduled = timers.current;
    const transitions = new Map<string, Visibility<T> | null>();

    for (const [key, timer] of scheduled) {
      const entry = visibility.get(key);
      if (entry?.observation !== timer.observation || entry.phase !== timer.phase ||
          (timer.phase === "pending" && !active.has(key))) {
        window.clearTimeout(timer.id);
        scheduled.delete(key);
      }
    }

    function schedule(key: string, observation: object, phase: NoticeTimer["phase"]) {
      if (scheduled.has(key)) return;
      const id = window.setTimeout(() => {
        setVisibility(previous => {
          const entry = previous.get(key);
          if (entry?.observation !== observation || entry.phase !== phase) return previous;
          return new Map(previous).set(key, { observation, phase: phase === "pending" ? "ready" : "visible" });
        });
      }, phase === "pending" ? SHOW_DELAY_MS : MINIMUM_VISIBLE_MS);
      // Keep ownership until React applies the callback's transition. An
      // intervening synchronous snapshot must not arm this timer a second time.
      scheduled.set(key, { id, observation, phase });
    }

    for (const [key, entry] of visibility) {
      const isActive = active.has(key);
      if (!isActive && entry.phase !== "holding") {
        transitions.set(key, null);
        continue;
      }

      if (entry.phase === "pending") {
        schedule(key, entry.observation, "pending");
      } else if (entry.phase === "ready" && displayed.has(key)) {
        // Only a notice with a visible row in this commit begins its hold.
        transitions.set(key, { ...entry, phase: "holding", lastValue: active.get(key)! });
      } else if (entry.phase === "holding") {
        schedule(key, entry.observation, "holding");
        if (isActive && entry.lastValue !== active.get(key)) {
          transitions.set(key, { ...entry, lastValue: active.get(key)! });
        }
      }
    }

    for (const key of active.keys()) {
      if (!visibility.has(key)) transitions.set(key, { phase: "pending", observation: {} });
    }
    if (transitions.size > 0) {
      setVisibility(previous => {
        const next = new Map(previous);
        for (const [key, entry] of transitions) {
          const before = visibility.get(key);
          const latest = previous.get(key);
          if (entry === null) {
            if (latest?.observation === before?.observation) next.delete(key);
            continue;
          }
          // A timer may have advanced this key before React applies the update.
          if (latest === before) next.set(key, entry);
        }
        return next;
      });
    }
  }, [active, displayed, visibility]);

  // Explicit dismissal releases the visual hold. Active state still follows
  // the backend's ordinary removal path.
  const releaseHold = useCallback((key: string) => {
    setVisibility(previous => {
      const entry = previous.get(key);
      return entry?.phase === "holding"
        ? new Map(previous).set(key, { observation: entry.observation, phase: "visible" })
        : previous;
    });
  }, []);

  return { displayed, releaseHold };
}
