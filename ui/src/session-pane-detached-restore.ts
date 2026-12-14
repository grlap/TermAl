// Owns detached message-stack position capture and restoration after a
// pane/session scroll-scope change: visible-message anchors, animation-frame
// convergence, native-scroll write ownership, bounded timeout, and cancellation.
// Observes short-list slots, measured clamps and deliberate collapses from
// transcript and queue toggles, including Hide buttons removed on collapse.
// Does not own tail-follow policy, response indicators, history loading, or
// virtualizer range selection; SessionPaneView.scroll.ts supplies those
// decisions through the host callbacks below.
// Split from: ui/src/SessionPaneView.scroll.ts.

import {
  MESSAGE_STACK_READER_LANDING_EVENT,
  type ReaderLandingDetail,
  writeMessageStackScrollTopImmediately,
} from "./message-stack-scroll-sync";
import type { PaneScrollPosition } from "./pane-scroll-position-migration";
import {
  atReaderScrollLimit,
  captureFirstVisibleMountedMessageAnchor,
  classifyMountedMessageAnchorClamp,
  findMountedMessageSlotById,
  mountedReaderPoint,
} from "./panels/virtualized-conversation-measurement";

const DETACHED_RESTORE_MAX_ATTEMPTS = 60;
const SCROLL_TOP_TOLERANCE_PX = 0.5;
const NATIVE_SCROLL_TOLERANCE_PX = 1;

type DetachedRestoreRecord = {
  expectedNativeTop: number | null;
  landedTop?: number;
  isRetrying: boolean;
  targetTop: number;
};

type DetachedRestoreHost = {
  getCurrentKey: () => string;
  getNode: () => HTMLElement | null;
  isTailFollowAttached: () => boolean;
  adoptMovedReader?: (node: HTMLElement) => boolean;
  notifyPositionRestore: (node: HTMLElement) => void;
  publishReachablePosition: (top: number) => void;
  publishSavedTarget: (top: number) => void;
  publishUnloadedNewerHistory: () => void;
};

export type ScheduleDetachedRestoreOptions = {
  host: DetachedRestoreHost;
  key: string;
  targetTop: number;
};

export type ConsumeDetachedRestoreScrollOptions = {
  key: string;
  node: HTMLElement;
  publishSavedTarget: (top: number) => void;
};

export type DetachedScrollRestoreController = ReturnType<
  typeof createDetachedScrollRestoreController
>;

function clampScrollTop(targetTop: number, maxScrollTop: number) {
  return Math.min(Math.max(targetTop, 0), maxScrollTop);
}

// Pending prompts share the scroll container but live outside the history
// window. Their search keys survive a remount and are not message IDs.
function queuedSlots(node: HTMLElement) {
  return node.querySelectorAll<HTMLElement>(".conversation-queued-tail .message-slot[data-session-search-item-key]");
}

export function findQueuedSlot(node: HTMLElement, itemKey: string) {
  return Array.from(queuedSlots(node)).find(slot => slot.dataset.sessionSearchItemKey === itemKey);
}

export function captureQueuedAnchor(node: HTMLElement): PaneScrollPosition["queuedAnchor"] {
  const viewport = node.getBoundingClientRect();
  for (const slot of queuedSlots(node)) {
    const itemKey = slot.dataset.sessionSearchItemKey;
    const rect = slot.getBoundingClientRect();
    if (itemKey && rect.bottom > viewport.top && rect.top < viewport.bottom) {
      return { itemKey, viewportOffsetPx: rect.top - viewport.top };
    }
  }
}

export function captureDetachedPaneScrollPosition(
  node: HTMLElement,
  top = node.scrollTop,
  pendingAnchor?: PaneScrollPosition["anchor"],
): PaneScrollPosition {
  // While restoration is provisional, the mounted card is not necessarily
  // the card the reader left. Recapture must not replace that known identity.
  const anchor = pendingAnchor ?? captureFirstVisibleMountedMessageAnchor(node, node);
  const queuedAnchor = anchor ? undefined : captureQueuedAnchor(node);
  return {
    ...(anchor ? { anchor } : {}),
    ...(queuedAnchor ? { queuedAnchor } : {}),
    shouldStick: false,
    top,
  };
}

// Later output may keep the stack scrollable even after the saved point
// disappears. Keep a provisional landing if the card is still visible.
// Otherwise use its last viewport, including when tab departure beats resize.
export function shortenedMessageLanding(
  node: HTMLElement,
  anchor: NonNullable<PaneScrollPosition["anchor"]>,
  initial: boolean,
): PaneScrollPosition | undefined {
  const slot = findMountedMessageSlotById(node, anchor.messageId);
  if (!slot) return;
  const rect = slot.getBoundingClientRect();
  const viewport = node.getBoundingClientRect();
  if (!initial && rect.bottom > viewport.top && rect.top < viewport.bottom) return;
  const depth = Math.max(0, rect.height - node.clientHeight);
  return {
    anchor: { messageId: anchor.messageId, viewportOffsetPx: -depth },
    top: Math.max(0, node.scrollTop + rect.top - viewport.top + depth),
    shouldStick: false,
  };
}

// A local list retry can outlive the original tab restore. Apply the same
// rules when leaving the tab and when its queued scroll arrives first.
export function classifyPaneReaderLanding(
  node: HTMLElement,
  saved: PaneScrollPosition | undefined,
  heldAnchor: PaneScrollPosition["anchor"],
) {
  if (saved?.queuedAnchor && findQueuedSlot(node, saved.queuedAnchor.itemKey)) {
    if (node.scrollTop === saved.top) return "unchanged";
    if (node.scrollTop < saved.top && atReaderScrollLimit(node)) return "clamped";
  }
  if (!saved?.anchor) return null;
  // A queued scroll or tab departure can beat the resize observer. A row
  // above the reader may have moved while scrollTop stayed exactly the same.
  if (node.scrollTop === saved.top) {
    const point = mountedReaderPoint(node, saved.anchor);
    if (point === "removed") return "removed";
    if (heldAnchor === saved.anchor) return "clamped";
    if (point === "available") return "unchanged";
  }
  return classifyMountedMessageAnchorClamp(node, node, saved.anchor, saved.top)?.kind ?? null;
}

export function preserveDetachedPaneScrollAnchor(
  savedPosition: PaneScrollPosition | undefined,
  top: number,
): PaneScrollPosition {
  const anchor = savedPosition?.anchor;
  return {
    ...(anchor ? { anchor } : {}),
    ...(savedPosition?.queuedAnchor ? { queuedAnchor: savedPosition.queuedAnchor } : {}),
    shouldStick: false,
    top,
  };
}

// Short-list slots are direct children of the page's history window.
// Observe those two child lists, never the streamed contents of a card.
export function observeDetachedMessageSlots(
  node: HTMLElement, page: HTMLElement, observer: ResizeObserver,
) {
  const previous = node.style.overflowAnchor;
  const slots = new Set<Element>();
  const changes = typeof MutationObserver === "function" ? new MutationObserver(syncSlots) : null;
  let historyWindow: Element | null | undefined;
  function syncSlots() {
    const current = page.querySelector(":scope > .conversation-history-window");
    if (current !== historyWindow) {
      historyWindow = current;
      changes?.disconnect();
      changes?.observe(page, { childList: true });
      if (current) changes?.observe(current, { childList: true });
    }
    for (const slot of slots) {
      if (!current || slot.parentElement !== current) {
        observer.unobserve(slot);
        slots.delete(slot);
      }
    }
    for (const slot of current?.children ?? []) {
      if (!slot.matches(".message-slot[data-message-id]") || slots.has(slot)) continue;
      slots.add(slot);
      observer.observe(slot);
    }
    // Suppress native anchoring only while we compensate these slots.
    node.style.overflowAnchor = slots.size ? "none" : previous;
  }
  syncSlots();
  return () => {
    changes?.disconnect();
    for (const slot of slots) observer.unobserve(slot);
    node.style.overflowAnchor = previous;
  };
}

type ReaderLandingHost = {
  isDetached: () => boolean;
  navigationGeneration: () => number;
  onMeasured: (detail: ReaderLandingDetail) => void;
  onScrollCapture: () => void;
  onPointerRelease: () => void;
  onBeforePointer: () => void;
  onCollapse: () => void;
};

export function createDetachedScrollRestoreController() {
  const restoreByKey = new Map<string, DetachedRestoreRecord>();
  let pendingRestore: { cancel: () => void; key: string } | null = null;
  let pendingCollapse: { frame: number; check: () => void } | null = null;

  function flushPendingCollapse() {
    const pending = pendingCollapse;
    if (!pending) return;
    pendingCollapse = null;
    window.cancelAnimationFrame(pending.frame);
    pending.check();
  }

  // A measured landing can precede native scroll delivery. A disclosure that the
  // reader explicitly closes is different: its resulting position is deliberate.
  function observeReaderLandings(node: HTMLElement, host: ReaderLandingHost) {
    function measured(event: Event) {
      if (event instanceof CustomEvent && host.isDetached()) host.onMeasured(event.detail);
    }
    // Both the native list listener and React can recapture the visible row.
    // Read the movement that preceded this event before either listener runs.
    function captureScroll(event: Event) {
      if (event.target === node && host.isDetached()) host.onScrollCapture();
    }
    // A drag can reach the end and reverse before the next native scroll.
    // Check the final motion before release clears the shared pointer lease.
    function captureRelease() {
      host.onPointerRelease();
    }
    // A touch sequence can finish without a pointerup or compatibility mouseup.
    function captureTouchEnd(event: TouchEvent) {
      if (event.touches.length === 0) host.onPointerRelease();
    }
    // The history listener can write a track jump on mousedown. Resolve
    // any undelivered movement before that write or a new pointer claim.
    function capturePress(event: MouseEvent | TouchEvent) {
      if ("button" in event && event.button !== 0) return;
      host.onBeforePointer();
    }
    function captureClick(event: MouseEvent) {
      if (!host.isDetached() || !(event.target instanceof Element)) return;
      const control = event.target.closest("button, summary");
      if (!control?.closest("[data-message-id], .conversation-queued-tail")) return;
      // A native summary toggles its parent after click dispatch. Check
      // the resulting open state so cancelled clicks cannot adopt a clamp.
      const details = control.matches("summary") ? control.parentElement : null;
      // The footer disappears. Verify the committed state on the persistent
      // toggle in the same disclosure, including when search keeps it open.
      const toggle = control.matches(".expandable-session-message-hide")
        ? control.closest(".prompt-expansion")?.querySelector(".prompt-expansion-toggle")
        : details ?? control;
      if (!toggle || !toggle.matches(details ? "details[open]" : '[aria-expanded="true"], [aria-pressed="true"]')) return;
      flushPendingCollapse();
      const generation = host.navigationGeneration();
      const previousTop = node.scrollTop;
      const attribute = toggle.hasAttribute("aria-expanded") ? "aria-expanded" : "aria-pressed";
      // Read the committed control and geometry before paint or earlier on
      // tab departure, for both keyboard and pointer activation.
      pendingCollapse = {
        frame: window.requestAnimationFrame(flushPendingCollapse),
        check() {
          if (
            host.isDetached() && host.navigationGeneration() === generation &&
            node.contains(toggle) && (details ? !details.hasAttribute("open") : toggle.getAttribute(attribute) === "false") &&
            // Output can already have raised the maximum after the browser
            // clamped the stack. The committed toggle and movement remain.
            node.scrollTop < previousTop - SCROLL_TOP_TOLERANCE_PX
          ) host.onCollapse();
        },
      };
    }
    node.addEventListener(MESSAGE_STACK_READER_LANDING_EVENT, measured);
    node.addEventListener("scroll", captureScroll, true);
    window.addEventListener("pointerup", captureRelease, true);
    window.addEventListener("mouseup", captureRelease, true);
    node.addEventListener("mousedown", capturePress, true);
    node.addEventListener("touchstart", capturePress, { capture: true, passive: true });
    node.addEventListener("touchend", captureTouchEnd, { capture: true, passive: true });
    node.addEventListener("click", captureClick, true);
    return () => {
      if (pendingCollapse) window.cancelAnimationFrame(pendingCollapse.frame);
      pendingCollapse = null;
      node.removeEventListener("click", captureClick, true);
      node.removeEventListener(MESSAGE_STACK_READER_LANDING_EVENT, measured);
      node.removeEventListener("scroll", captureScroll, true);
      window.removeEventListener("pointerup", captureRelease, true);
      window.removeEventListener("mouseup", captureRelease, true);
      node.removeEventListener("mousedown", capturePress, true);
      node.removeEventListener("touchstart", capturePress, true);
      node.removeEventListener("touchend", captureTouchEnd, true);
    };
  }

  function cancel(key: string) {
    if (pendingRestore?.key === key) {
      const pendingCancel = pendingRestore.cancel;
      pendingRestore = null;
      pendingCancel();
    }
    restoreByKey.delete(key);
  }

  function consumeNativeScroll({
    key,
    node,
    publishSavedTarget,
  }: ConsumeDetachedRestoreScrollOptions) {
    const detachedRestore = restoreByKey.get(key);
    if (!detachedRestore) {
      return false;
    }

    // Native scroll events can arrive after either the clamped first write or
    // the final write of a virtualized restore. Explicit navigation cancels
    // this controller before moving. Keep the saved absolute target while
    // convergence is active, then release ownership so later virtualizer
    // anchor corrections can publish their real positions.
    const matchesExpectedWrite =
      detachedRestore.expectedNativeTop !== null &&
      Math.abs(node.scrollTop - detachedRestore.expectedNativeTop) <=
        NATIVE_SCROLL_TOLERANCE_PX;
    if (matchesExpectedWrite || detachedRestore.isRetrying) {
      detachedRestore.landedTop = node.scrollTop;
      publishSavedTarget(detachedRestore.targetTop);
      if (matchesExpectedWrite) {
        detachedRestore.expectedNativeTop = null;
        if (!detachedRestore.isRetrying) {
          cancel(key);
        }
      }
      return true;
    }

    cancel(key);
    return false;
  }

  function schedule({
    host,
    key: restoreKey,
    targetTop,
  }: ScheduleDetachedRestoreOptions) {
    cancel(restoreKey);
    const detachedRestore: DetachedRestoreRecord = {
      expectedNativeTop: null,
      isRetrying: true,
      targetTop,
    };
    restoreByKey.set(restoreKey, detachedRestore);
    let frameId = 0;
    let releaseFrameId = 0;
    let attempts = 0;
    let cancelled = false;
    const initialNode = host.getNode();
    let previousMaxScrollTop = Math.max(
      (initialNode?.scrollHeight ?? 0) - (initialNode?.clientHeight ?? 0),
      0,
    );

    const clearPendingCancel = () => {
      if (pendingRestore?.cancel === cleanup) {
        pendingRestore = null;
      }
    };
    const cleanup = () => {
      cancelled = true;
      clearPendingCancel();
      if (restoreByKey.get(restoreKey) === detachedRestore) {
        restoreByKey.delete(restoreKey);
      }
      if (frameId !== 0) {
        window.cancelAnimationFrame(frameId);
        frameId = 0;
      }
      if (releaseFrameId !== 0) {
        window.cancelAnimationFrame(releaseFrameId);
        releaseFrameId = 0;
      }
    };
    const finish = () => {
      detachedRestore.isRetrying = false;
      if (detachedRestore.expectedNativeTop === null) {
        cleanup();
        return;
      }
      // Browser native scroll delivery normally consumes the marker first.
      // This one-frame bound prevents a missing/coalesced native event from
      // turning restore ownership into permanent scroll authority.
      releaseFrameId = window.requestAnimationFrame(() => {
        releaseFrameId = 0;
        cleanup();
      });
    };
    const restoreTarget = () => {
      const node = host.getNode();
      const currentRestore = restoreByKey.get(restoreKey);
      if (
        !node ||
        currentRestore !== detachedRestore ||
        currentRestore.targetTop !== targetTop ||
        host.isTailFollowAttached()
      ) {
        return false;
      }

      const maxScrollTop = Math.max(
        node.scrollHeight - node.clientHeight,
        0,
      );
      const nextTop = clampScrollTop(targetTop, maxScrollTop);
      detachedRestore.expectedNativeTop = null;
      host.publishSavedTarget(targetTop);
      if (Math.abs(node.scrollTop - nextTop) > SCROLL_TOP_TOLERANCE_PX) {
        writeMessageStackScrollTopImmediately(node, nextTop);
        detachedRestore.expectedNativeTop = node.scrollTop;
      }
      // The virtualizer must adopt restore authority even when the reused DOM
      // already has this exact numeric offset.
      detachedRestore.landedTop = node.scrollTop;
      host.notifyPositionRestore(node);
      return targetTop <= maxScrollTop + NATIVE_SCROLL_TOLERANCE_PX;
    };
    const tick = () => {
      frameId = 0;
      if (
        cancelled ||
        host.getCurrentKey() !== restoreKey ||
        restoreByKey.get(restoreKey) !== detachedRestore
      ) {
        return;
      }

      attempts += 1;
      const node = host.getNode();
      // Native navigation can precede both scroll delivery and the next
      // frame of the numeric fallback. Adoption cancels this request.
      if (node && host.adoptMovedReader?.(node)) return;
      const maxScrollTop = node
        ? Math.max(node.scrollHeight - node.clientHeight, 0)
        : previousMaxScrollTop;
      const geometryChanged =
        Math.abs(maxScrollTop - previousMaxScrollTop) >
        SCROLL_TOP_TOLERANCE_PX;
      previousMaxScrollTop = maxScrollTop;
      const nextTop = clampScrollTop(targetTop, maxScrollTop);
      const actualPositionChanged = node
        ? Math.abs(node.scrollTop - nextTop) > SCROLL_TOP_TOLERANCE_PX
        : false;
      const reachedTarget =
        node && (geometryChanged || actualPositionChanged)
          ? restoreTarget()
          : Boolean(
              node &&
                targetTop <= maxScrollTop + NATIVE_SCROLL_TOLERANCE_PX &&
                Math.abs(node.scrollTop - targetTop) <=
                  SCROLL_TOP_TOLERANCE_PX,
            );
      if (reachedTarget) {
        finish();
        return;
      }
      if (attempts >= DETACHED_RESTORE_MAX_ATTEMPTS) {
        // A virtualizer may never make the old absolute offset reachable
        // after history truncation or materially different measurements.
        // Release authority deterministically at the actual clamped position.
        detachedRestore.expectedNativeTop = null;
        detachedRestore.isRetrying = false;
        if (node) {
          host.publishReachablePosition(node.scrollTop);
        }
        host.publishUnloadedNewerHistory();
        cleanup();
        return;
      }
      frameId = window.requestAnimationFrame(tick);
    };

    pendingRestore = {
      cancel: cleanup,
      key: restoreKey,
    };
    // Verify once after the virtualizer commits the position_restore range.
    // Outgoing DOM can make the target look synchronously reachable while the
    // incoming range changes geometry before the next paint.
    restoreTarget();
    frameId = window.requestAnimationFrame(tick);
    return cleanup;
  }

  return {
    cancel,
    consumeNativeScroll,
    flushPendingCollapse,
    getLandedTop: (key: string) => restoreByKey.get(key)?.landedTop,
    observeReaderLandings,
    schedule,
  };
}
