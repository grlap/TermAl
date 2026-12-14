// Owns the display timers for temporary notices in the conversation.
import { useCallback, useLayoutEffect, useMemo, useRef, useState } from "react";

const SHOW_DELAY_MS = 5000;
const MINIMUM_VISIBLE_MS = 4000;

type Visibility<T> = { observation: object } & (
  | { phase: "pending"; lastValue: T }
  // The show delay elapsed; a visible row may still be waiting for space.
  | { phase: "ready"; lastValue: T }
  | { phase: "holding"; lastValue: T }
  // The minimum hold elapsed; release when the active status disappears.
  | { phase: "visible" }
);

type NoticeTimer = { id: number; observation: object; phase: "pending" | "holding" };

// The caller owns the session boundary and passes keys for logical notices,
// independent of changing labels, progress details, or snapshot identity.
export function useTemporaryConversationNotices<T>(
  active: ReadonlyMap<string, T>,
  {
    canDisplay = true, limit = Infinity, showImmediately = false, minimumVisibleMs,
    requirePresentation = false, retainUntilPresented,
  }: {
    canDisplay?: boolean;
    limit?: number;
    showImmediately?: boolean;
    minimumVisibleMs?: number;
    requirePresentation?: boolean;
    retainUntilPresented?: (value: T) => boolean;
  } = {},
) {
  const [visibility, setVisibility] = useState<ReadonlyMap<string, Visibility<T>>>(
    () => new Map(),
  );
  const timers = useRef(new Map<string, NoticeTimer>());
  const displayed = useMemo(() => {
    const notices = new Map<string, T>();
    if (!canDisplay) return notices;
    // Keep the original order of overlapping waits across snapshot updates.
    for (const [key, entry] of visibility) {
      if (notices.size >= limit) break;
      if (entry.phase !== "pending" && active.has(key)) {
        notices.set(key, active.get(key)!);
      } else if (!showImmediately && (entry.phase === "holding" ||
          (entry.phase === "ready" && retainUntilPresented?.(entry.lastValue)))) {
        notices.set(key, entry.lastValue);
      }
    }
    // New immediate notices can occupy a slot on their first render,
    // before the layout effect registers them for the minimum display time.
    if (showImmediately) {
      for (const [key, value] of active) {
        if (notices.size >= limit) break;
        notices.set(key, value);
      }
    }
    return notices;
  }, [active, canDisplay, showImmediately, limit, retainUntilPresented, visibility]);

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

    function schedule(key: string, observation: object, phase: NoticeTimer["phase"], duration: number) {
      if (scheduled.has(key)) return;
      const id = window.setTimeout(() => {
        setVisibility(previous => {
          const entry = previous.get(key);
          if (entry?.observation !== observation || entry.phase !== phase) return previous;
          return new Map(previous).set(key, entry.phase === "pending"
            ? { observation, phase: "ready", lastValue: entry.lastValue }
            : { observation, phase: "visible" });
        });
      }, duration);
      // Keep ownership until React applies the callback's transition. An
      // intervening synchronous snapshot must not arm this timer a second time.
      scheduled.set(key, { id, observation, phase });
    }

    for (const [key, entry] of visibility) {
      const isActive = active.has(key);
      // A replacement like Working → Waiting takes over the same line.
      // Never bring the old label back when the replacement ends.
      if (!isActive) {
        const retain = entry.phase === "holding" ||
          (entry.phase === "ready" && retainUntilPresented?.(entry.lastValue));
        if (showImmediately || !retain) {
          transitions.set(key, null);
          continue;
        }
      }

      if (entry.phase === "pending") {
        schedule(key, entry.observation, "pending", SHOW_DELAY_MS);
      } else if (entry.phase === "ready" && displayed.has(key) && !requirePresentation) {
        // Only a notice with a visible row in this commit begins its hold.
        transitions.set(key, { ...entry, phase: "holding", lastValue: displayed.get(key)! });
      } else if (entry.phase === "holding") {
        schedule(key, entry.observation, "holding", minimumVisibleMs ?? MINIMUM_VISIBLE_MS);
        if (isActive && entry.lastValue !== active.get(key)) {
          transitions.set(key, { ...entry, lastValue: active.get(key)! });
        }
      }
    }

    for (const [key, value] of active) {
      if (!visibility.has(key)) {
        transitions.set(key, {
          phase: showImmediately ? "ready" : "pending",
          observation: {},
          lastValue: value,
        });
      }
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
  }, [active, displayed, showImmediately, minimumVisibleMs, requirePresentation, retainUntilPresented, visibility]);

  // A scrollable list can mount rows outside its viewport. Capture this
  // observation so a late notification cannot start a subsequent attempt.
  function onFirstPresentation(key: string) {
    const entry = visibility.get(key);
    const value = displayed.get(key);
    if (entry?.phase !== "ready" || value === undefined) return;
    return () => setVisibility(previous => previous.get(key) === entry
      ? new Map(previous).set(key, { ...entry, phase: "holding", lastValue: value })
      : previous);
  }

  // Explicit dismissal releases the visual hold. Active state still follows
  // the backend's ordinary removal path.
  const releaseHold = useCallback((key: string) => {
    setVisibility(previous => {
      const entry = previous.get(key);
      return entry?.phase === "holding" || entry?.phase === "ready"
        ? new Map(previous).set(key, { observation: entry.observation, phase: "visible" })
        : previous;
    });
  }, []);

  function hasFinishedReadingInterval(key: string) {
    return visibility.get(key)?.phase === "visible";
  }

  return { displayed, releaseHold, onFirstPresentation, hasFinishedReadingInterval };
}
