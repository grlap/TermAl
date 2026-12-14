// Owns the message-stack DOM event seam, browser keyboard-scroll semantics, and
// the short-lived DOM authority metadata shared by the pane and virtualizer.
// Does not decide pane tail-follow policy, virtualizer reconciliation, or
// history loading; those consumers interpret the normalized events and leases.

import { detectBrowserPlatform, isApplePlatform } from "./browser-platform";
import type { PaneScrollPosition } from "./pane-scroll-position-migration";
import { classifyScrollbarPress } from "./panels/message-stack-scrollbar-press";
import {
  canNestedScrollableConsumeWheel,
  hasNestedVerticalScroller,
  normalizeWheelDelta,
} from "./app-utils";

export const MESSAGE_STACK_SCROLL_WRITE_EVENT =
  "termal:message-stack-scroll-write";
export const MESSAGE_STACK_READER_LANDING_EVENT =
  "termal:message-stack-reader-landing";
export const MESSAGE_STACK_BOTTOM_REPIN_REQUEST_EVENT =
  "termal:message-stack-bottom-repin-request";
export const MESSAGE_STACK_USER_SCROLL_INTENT_EVENT =
  "termal:message-stack-user-scroll-intent";
export const MESSAGE_STACK_NAVIGATION_START_EVENT =
  "termal:message-stack-navigation-start";

type MeasuredReaderLanding = {
  anchor: NonNullable<PaneScrollPosition["anchor"]>;
  state: "limited" | "removed" | "corrected";
};

export type MeasuredReaderMovement = {
  anchor: MeasuredReaderLanding["anchor"];
  top: number;
  deltaPx: number;
  ownedArrival: boolean;
};

// A history correction can land before the reader's own scroll event.
// Only the movement before compensation counts toward bottom follow.
export type ReaderLandingDetail = MeasuredReaderLanding | {
  state: "prefix";
  previousTop: number;
  movement?: MeasuredReaderMovement;
} | {
  state: "arrival";
  deltaPx: number;
  accepted: boolean;
} | {
  state: "moved";
  anchor: MeasuredReaderLanding["anchor"] | null;
  // Only a move first observed during compensation still needs a tail check.
  unmeasuredDeltaPx: number | undefined;
};

export function notifyMessageStackPrefixCorrection(
  node: HTMLElement, previousTop: number, movement?: MeasuredReaderMovement,
) {
  markMessageStackVirtualizerPositionCorrection(node, node.scrollTop);
  node.dispatchEvent(new CustomEvent<ReaderLandingDetail>(MESSAGE_STACK_READER_LANDING_EVENT, {
    detail: { state: "prefix", previousTop, movement },
  }));
}

// The list saw an input-owned end position. The pane decides whether the
// loaded end is live before layout can mask that movement.
export function requestMessageStackReaderArrival(node: HTMLElement, deltaPx: number) {
  const detail: ReaderLandingDetail = { state: "arrival", deltaPx, accepted: false };
  node.dispatchEvent(new CustomEvent(MESSAGE_STACK_READER_LANDING_EVENT, { detail }));
  return detail.accepted;
}

export function notifyMessageStackReaderMovement(
  node: HTMLElement,
  anchor: MeasuredReaderLanding["anchor"] | null,
  unmeasuredDeltaPx: number | undefined,
) {
  node.dispatchEvent(new CustomEvent<ReaderLandingDetail>(MESSAGE_STACK_READER_LANDING_EVENT, {
    detail: { state: "moved", anchor, unmeasuredDeltaPx },
  }));
}

export function notifyMessageStackReaderLanding(
  node: HTMLElement,
  { messageId, viewportOffsetPx }: MeasuredReaderLanding["anchor"],
  state: MeasuredReaderLanding["state"],
) {
  node.dispatchEvent(new CustomEvent<ReaderLandingDetail>(MESSAGE_STACK_READER_LANDING_EVENT, {
    detail: { anchor: { messageId, viewportOffsetPx }, state },
  }));
}

// Revoke asynchronous seeks before a new owner admits history or writes scroll.
// This is authority invalidation, not a geometry change or a FOLLOW decision.
// Origin identity lets an initiator ignore its own signal without masking
// nested reader input or another navigation on the same node.
export function notifyMessageStackNavigationStart(node: HTMLElement, origin?: object) {
  node.dispatchEvent(new CustomEvent(MESSAGE_STACK_NAVIGATION_START_EVENT, {
    detail: { origin },
  }));
}

export const MESSAGE_STACK_BOTTOM_FOLLOW_SCROLL_MS = 1200;
export const MESSAGE_STACK_KEYBOARD_OWNERSHIP_MS =
  MESSAGE_STACK_BOTTOM_FOLLOW_SCROLL_MS;
export const MESSAGE_STACK_WHEEL_OWNERSHIP_MS = 120;
// Tolerance for measured anchor geometry. Two scrollTop readings from
// the browser can be compared directly, even at fractional zoom.
export const ANCHOR_TOLERANCE_PX = 0.5;

// Some browsers make later WheelEvents in one gesture non-cancelable. The
// pane capture arbiter still needs to revoke those stale events before any
// bubble-phase pane, React, or virtualizer consumer mutates scroll authority.
// A WeakSet carries that same-event decision without retaining the event.
const suppressedMessageStackWheelEvents = new WeakSet<Event>();

type TouchPoint = Pick<Touch, "clientX" | "clientY">;
export type MessageStackTouch = {
  nested: boolean;
  startX: number;
  startY: number;
  lastY: number;
  horizontalExtent: number;
};

const nestedTouchTargets = new WeakMap<TouchEvent, { container: HTMLElement; nested: boolean }>();

export function startMessageStackTouch(event: TouchEvent, container: HTMLElement): MessageStackTouch | null {
  const point = event.touches[0];
  if (!point) return null;
  // Classify once for the pane and list, before the inner scroller can
  // reach its edge. Native chaining can still move the stack afterwards.
  let route = nestedTouchTargets.get(event);
  if (route?.container !== container) {
    route = { container, nested: hasNestedVerticalScroller(point.target ?? event.target, container) };
    nestedTouchTargets.set(event, route);
  }
  return {
    nested: route.nested,
    startX: point.clientX,
    startY: point.clientY,
    lastY: point.clientY,
    horizontalExtent: 0,
  };
}

// A pan can double back across its starting point. Keep its horizontal
// extent until vertical travel overtakes it. Prewarming needs each step.
export function measureMessageStackTouch(gesture: MessageStackTouch | null, point: TouchPoint | undefined) {
  if (!gesture || !point) return null;
  const deltaY = gesture.lastY - point.clientY;
  gesture.lastY = point.clientY;
  gesture.horizontalExtent = Math.max(gesture.horizontalExtent, Math.abs(point.clientX - gesture.startX));
  const horizontal = gesture.horizontalExtent > Math.abs(point.clientY - gesture.startY);
  return { deltaY, requiresStackMovement: gesture.nested || horizontal };
}

type MessageStackWheelRouting = {
  container: HTMLElement;
  deltaY: number;
  nestedScrollableConsumes: boolean;
};

const messageStackWheelRoutingByEvent = new WeakMap<
  WheelEvent,
  MessageStackWheelRouting
>();

// Capture, bubble, React, and virtualizer listeners all inspect the same native
// WheelEvent. Cache the layout-sensitive nested-scroller walk on that event so
// every consumer reaches one classification without repeating style reads.
export function resolveMessageStackWheelRouting(
  event: WheelEvent,
  container: HTMLElement,
) {
  const cached = messageStackWheelRoutingByEvent.get(event);
  if (cached?.container === container) {
    return cached;
  }
  const deltaY = normalizeWheelDelta(event, container);
  const routing = {
    container,
    deltaY,
    nestedScrollableConsumes:
      Math.abs(deltaY) >= 0.5 &&
      canNestedScrollableConsumeWheel(event.target, container, deltaY),
  };
  messageStackWheelRoutingByEvent.set(event, routing);
  return routing;
}

export function markMessageStackWheelEventSuppressed(event: WheelEvent) {
  suppressedMessageStackWheelEvents.add(event);
}

export function isMessageStackWheelEventSuppressed(event: Event) {
  return suppressedMessageStackWheelEvents.has(event);
}

export type MessageStackNativeScrollOwner =
  | "focus"
  | "keyboard"
  | "pointer"
  | "touch"
  | "wheel";

export type MessageStackNativeScrollOwnership = {
  direction: "down" | "up" | null;
  owner: MessageStackNativeScrollOwner;
};

type MessageStackNativeScrollOwnershipLease =
  MessageStackNativeScrollOwnership & {
    expiresAt: number;
    releasedThumb?: { top: number; height: number; viewport: number };
    focusNavigation?: {
      target: HTMLElement;
      targetTop: number;
    };
  };

const messageStackNativeScrollOwnership = new WeakMap<
  HTMLElement,
  MessageStackNativeScrollOwnershipLease
>();

// Pending focus evidence must not replace a real wheel/key/touch lease. It
// becomes an owner only after the focus operation proves viewport movement.
const pendingMessageStackFocusNavigation = new WeakMap<HTMLElement, object>();

type MessageStackPointerReleaseObserver = {
  cleanup: () => void;
  correctThumbOrigin: (top?: number) => void;
  subscribers: number;
};

const messageStackPointerReleaseObservers = new WeakMap<
  HTMLElement,
  MessageStackPointerReleaseObserver
>();

function messageStackScrollNow() {
  return globalThis.performance?.now() ?? Date.now();
}

export function claimMessageStackNativeScrollOwnership(
  node: HTMLElement,
  ownership: MessageStackNativeScrollOwnership,
  durationMs: number,
) {
  pendingMessageStackFocusNavigation.delete(node);
  messageStackNativeScrollOwnership.set(node, {
    ...ownership,
    expiresAt: messageStackScrollNow() + Math.max(durationMs, 0),
  });
}

// A held selection/scrollbar drag is a lifecycle, not a momentum timeout.
// Both consumers install the shared release observer before claiming it.
export function claimMessageStackPointerScrollOwnership(node: HTMLElement) {
  claimMessageStackNativeScrollOwnership(
    node,
    { direction: null, owner: "pointer" },
    Number.POSITIVE_INFINITY,
  );
}

export function armMessageStackFocusScrollOwnership(
  node: HTMLElement,
  target: HTMLElement,
  onMovement?: (direction: "down" | "up") => void,
) {
  // A click can also focus an editable descendant before selection dragging.
  // Preserve the held pointer's direction-agnostic lifetime in that case.
  if (peekMessageStackNativeScrollOwnership(node)?.owner === "pointer") {
    return;
  }
  const previousLease = messageStackNativeScrollOwnership.get(node);
  const pending = {};
  const startTop = node.scrollTop;
  pendingMessageStackFocusNavigation.set(node, pending);
  // focus() completes its default auto scroll after focusing steps. Observe
  // that operation before later tasks/frames, not a later layout snapshot.
  // preventScroll leaves no evidence and must not own a future browser clamp.
  queueMicrotask(() => {
    if (pendingMessageStackFocusNavigation.get(node) !== pending) {
      return;
    }
    pendingMessageStackFocusNavigation.delete(node);
    const delta = node.scrollTop - startTop;
    if (
      messageStackNativeScrollOwnership.get(node) !== previousLease ||
      !node.contains(target) ||
      node.ownerDocument.activeElement !== target ||
      Math.abs(delta) <= 0.25
    ) {
      return;
    }
    const provenDirection = delta < 0 ? "up" : "down";
    messageStackNativeScrollOwnership.set(node, {
      direction: provenDirection,
      owner: "focus",
      expiresAt: Number.POSITIVE_INFINITY,
      focusNavigation: { target, targetTop: node.scrollTop },
    });
    // Publish before any queued restore or paint, not at delayed native
    // delivery. The eventual native event only consumes this landing proof.
    onMovement?.(provenDirection);
  });
}

export function clearMessageStackNativeScrollOwnership(
  node: HTMLElement,
  owner?: MessageStackNativeScrollOwner,
) {
  if (owner === undefined || owner === "focus") {
    pendingMessageStackFocusNavigation.delete(node);
  }
  const current = messageStackNativeScrollOwnership.get(node);
  if (!current || (owner !== undefined && current.owner !== owner)) {
    return;
  }
  messageStackNativeScrollOwnership.delete(node);
}

// Pointer ownership can survive React listener re-registration while a
// scrollbar drag is still in flight. Keep one node-scoped release observer and
// reference-count its consumers so rerenders cannot manufacture a lost mouseup.
export function observeMessageStackPointerOwnershipRelease(
  node: HTMLElement,
) {
  let observer = messageStackPointerReleaseObservers.get(node);
  if (!observer) {
    const ownerDocument = node.ownerDocument;
    const ownerWindow = ownerDocument.defaultView;
    let thumb: { y: number; top: number } | undefined;
    const press = (event: MouseEvent) => {
      if (event.button !== 0) return;
      thumb = event.target === node && classifyScrollbarPress(node, event.clientX, event.clientY)?.kind === "thumb"
        ? { y: event.clientY, top: node.scrollTop } : undefined;
    };
    const release = (event?: Event) => {
      const start = thumb;
      thumb = undefined;
      const lease = messageStackNativeScrollOwnership.get(node);
      if (lease?.owner !== "pointer") return;
      if (event?.type === "mouseup" && lease.releasedThumb) return;
      // Chrome can expose the thumb's final scrollTop after both pointerup
      // and mouseup. Allow just that frame, only for a real thumb drag.
      if (start && ownerWindow && event instanceof MouseEvent &&
          (event.type === "mouseup" || event.type === "pointerup") &&
          (event.clientY !== start.y || node.scrollTop !== start.top)) {
        lease.releasedThumb = { top: node.scrollTop, height: node.scrollHeight, viewport: node.clientHeight };
        ownerWindow.requestAnimationFrame(() => {
          if (messageStackNativeScrollOwnership.get(node) === lease) clearMessageStackNativeScrollOwnership(node, "pointer");
        });
        return;
      }
      clearMessageStackNativeScrollOwnership(node, "pointer");
    };
    const releaseOnWindowBlur = () => {
      release();
      clearMessageStackNativeScrollOwnership(node, "focus");
    };
    node.addEventListener("mousedown", press, true);
    node.addEventListener("lostpointercapture", release);
    ownerDocument.addEventListener("mouseup", release);
    ownerDocument.addEventListener("pointerup", release);
    ownerDocument.addEventListener("pointercancel", release);
    ownerDocument.addEventListener("contextmenu", release, true);
    ownerDocument.addEventListener("dragend", release, true);
    ownerWindow?.addEventListener("blur", releaseOnWindowBlur);
    observer = {
      correctThumbOrigin(top) {
        if (thumb) thumb.top = top ?? node.scrollTop;
      },
      cleanup: () => {
        node.removeEventListener("mousedown", press, true);
        node.removeEventListener("lostpointercapture", release);
        ownerDocument.removeEventListener("mouseup", release);
        ownerDocument.removeEventListener("pointerup", release);
        ownerDocument.removeEventListener("pointercancel", release);
        ownerDocument.removeEventListener("contextmenu", release, true);
        ownerDocument.removeEventListener("dragend", release, true);
        ownerWindow?.removeEventListener("blur", releaseOnWindowBlur);
      },
      subscribers: 0,
    };
    messageStackPointerReleaseObservers.set(node, observer);
  }
  observer.subscribers += 1;

  let active = true;
  return () => {
    if (!active) {
      return;
    }
    active = false;
    const current = messageStackPointerReleaseObservers.get(node);
    if (!current) {
      return;
    }
    current.subscribers -= 1;
    if (current.subscribers <= 0) {
      current.cleanup();
      clearMessageStackNativeScrollOwnership(node, "pointer");
      messageStackPointerReleaseObservers.delete(node);
    }
  };
}

export function peekMessageStackNativeScrollOwnership(
  node: HTMLElement,
): MessageStackNativeScrollOwnership | null {
  const current = messageStackNativeScrollOwnership.get(node);
  if (!current) {
    return null;
  }
  const thumb = current.releasedThumb;
  if (thumb && (node.scrollTop === thumb.top || node.scrollHeight !== thumb.height ||
      node.clientHeight !== thumb.viewport)) {
    return null;
  }
  const focus = current.focusNavigation;
  if (focus) {
    if (
      !node.contains(focus.target) ||
      node.ownerDocument.activeElement !== focus.target ||
      Math.abs(node.scrollTop - focus.targetTop) > 0.25
    ) {
      messageStackNativeScrollOwnership.delete(node);
      return null;
    }
  }
  if (current.expiresAt < messageStackScrollNow()) {
    messageStackNativeScrollOwnership.delete(node);
    return null;
  }
  return {
    direction: current.direction,
    owner: current.owner,
  };
}

const ownershipByNativeEvent = new WeakMap<Event, {
  node: HTMLElement;
  ownership: MessageStackNativeScrollOwnership | null;
}>();

// A proven focus or released thumb landing owns one event, shared by both listener
// orders. Consuming the lease cannot hide it from the second listener, and a
// different event cannot reuse it even if both events arrive in one task.
export function readMessageStackNativeScrollOwnershipForEvent(
  node: HTMLElement,
  event?: Event,
) {
  const cached = event ? ownershipByNativeEvent.get(event) : undefined;
  if (cached?.node === node) {
    return cached.ownership;
  }
  const ownership = peekMessageStackNativeScrollOwnership(node);
  if (event && (ownership?.owner === "focus" || messageStackNativeScrollOwnership.get(node)?.releasedThumb)) {
    ownershipByNativeEvent.set(event, { node, ownership });
    clearMessageStackNativeScrollOwnership(node);
  }
  return ownership;
}

// The virtualizer native listener owns the true per-tick delta. It is the only
// consumer allowed to revoke a lease for directional conflict; pane and input
// observers only peek, so listener order cannot make them delete shared state.
export function revokeMessageStackNativeScrollOwnershipOnConflict(
  node: HTMLElement,
  scrollDelta: number,
  event?: Event,
) {
  const current = readMessageStackNativeScrollOwnershipForEvent(node, event);
  if (!current) {
    return false;
  }
  const observedDirection =
    scrollDelta < -0.5 ? "up" : scrollDelta > 0.5 ? "down" : null;
  if (
    current.direction !== null &&
    observedDirection !== null &&
    current.direction !== observedDirection
  ) {
    messageStackNativeScrollOwnership.delete(node);
    if (event) {
      // A consumed focus lease can already live only on this event. Keep a
      // null verdict so later listeners cannot resurrect the revoked owner.
      ownershipByNativeEvent.set(event, { node, ownership: null });
    }
    return true;
  }
  return false;
}

export function messageStackNativeScrollOwnershipMovesTowardBottom(
  ownership: MessageStackNativeScrollOwnership | null,
) {
  return Boolean(
    ownership &&
      (ownership.direction === "down" ||
        ownership.owner === "pointer" ||
        ownership.owner === "touch"),
  );
}

// A native event reports geometry, not its cause. A transient content shrink
// can clamp the viewport before regrowth hides that shrink from both listeners.
// Only a matching input owner may create a new escape from FOLLOW; an already
// detached reader keeps authority even after the input lease expires.
export function nativeScrollPreservesFollowAuthority({
  tailFollowIntent,
  isDetachedFromBottom,
  ownership,
  scrollDelta,
}: {
  tailFollowIntent: boolean;
  isDetachedFromBottom: boolean;
  ownership: MessageStackNativeScrollOwnership | null;
  scrollDelta: number;
}) {
  const inputOwnsMovement =
    ownership !== null &&
    Math.abs(scrollDelta) > 0.25 &&
    (ownership.direction === null ||
      (scrollDelta < 0 && ownership.direction === "up") ||
      (scrollDelta > 0 && ownership.direction === "down"));
  return tailFollowIntent && !isDetachedFromBottom && !inputOwnsMovement;
}

export type MessageStackScrollWriteKind =
  | "incremental"
  | "page_jump"
  | "seek"
  | "position_restore"
  | "bottom_pin"
  | "bottom_boundary"
  | "bottom_follow";

export type MessageStackScrollWriteSource = "programmatic" | "user";

export type MessageStackScrollWriteDetail = {
  scrollKind?: MessageStackScrollWriteKind;
  scrollSource?: MessageStackScrollWriteSource;
  // Only a settled position_restore can replace the old reading point.
  adoptedAnchor?: PaneScrollPosition["anchor"];
  // Restoring a known message can intentionally leave space at a history edge.
  restoringMessage?: boolean;
};

const pendingVirtualizerPositionCorrections = new WeakMap<
  HTMLElement,
  number
>();

// Virtualized height/anchor reconciliation can legitimately change scrollTop
// while pane tail-follow remains detached. Mark that one pending native scroll
// so the pane does not confuse it with a late tick from a canceled smooth
// bottom-follow animation and rewind the corrected visible anchor.
export function markMessageStackVirtualizerPositionCorrection(
  node: HTMLElement,
  targetScrollTop: number,
) {
  if (!Number.isFinite(targetScrollTop)) {
    pendingVirtualizerPositionCorrections.delete(node);
    return;
  }
  const top = Math.max(targetScrollTop, 0);
  pendingVirtualizerPositionCorrections.set(node, top);
  syncThumbAfterScrollWrite(node, top);
}

// Pane and list corrections move the origin of a held thumb. A write
// after release supersedes the thumb's pending native frame instead.
function syncThumbAfterScrollWrite(node: HTMLElement, top?: number) {
  messageStackPointerReleaseObservers.get(node)?.correctThumbOrigin(top);
  if (messageStackNativeScrollOwnership.get(node)?.releasedThumb) {
    clearMessageStackNativeScrollOwnership(node, "pointer");
  }
}

export function clearMessageStackVirtualizerPositionCorrection(
  node: HTMLElement,
) {
  pendingVirtualizerPositionCorrections.delete(node);
}

// A browser clamp can overtake an undelivered correction while the thumb
// is held. Its displacement is not evidence of a drag at release.
export function recordMessageStackPassiveClamp(node: HTMLElement) {
  clearMessageStackVirtualizerPositionCorrection(node);
  messageStackPointerReleaseObservers.get(node)?.correctThumbOrigin(node.scrollTop);
}

// A layout retry or tab departure can beat native scroll delivery. Leave
// the correction available for the pane's eventual scroll event.
export function peekMessageStackVirtualizerPositionCorrection(node: HTMLElement) {
  return pendingVirtualizerPositionCorrections.get(node);
}

export function consumeMessageStackVirtualizerPositionCorrection(
  node: HTMLElement,
) {
  const targetScrollTop = pendingVirtualizerPositionCorrections.get(node);
  if (targetScrollTop === undefined) {
    return false;
  }
  // A marker owns at most the first native frame after its write. If the
  // browser coalesced or clamped that write, a later reader scroll must not be
  // reclassified merely because it happens to land on the stale target.
  pendingVirtualizerPositionCorrections.delete(node);
  return node.scrollTop === targetScrollTop;
}

export type MessageStackBottomRepinRequestDetail = {
  authorityPresent: boolean;
  beforePaint: boolean;
};

export type MessageStackBottomRepinRequestOptions = {
  beforePaint?: boolean;
};

export type MessageStackUserScrollIntentDetail = {
  // A focus prelude does not grant navigation or history-demand authority.
  // Its input owner must first prove that focus actually moved the viewport.
  pendingNativeMovement?: boolean;
  // A native gesture has already moved the stack and stopped off the end.
  landedAwayFromBottom?: boolean;
  detachFromBottomAtBoundary?: boolean;
  direction: "up" | "down";
  scrollKind: Extract<
    MessageStackScrollWriteKind,
    "incremental" | "page_jump"
  >;
  sourceKeyboardEvent?: KeyboardEvent;
  viewportCanMove: boolean;
};

export type MessageStackKeyboardScrollIntent = {
  direction: "up" | "down";
  // Seek remains a classifier result so capture-phase consumers can identify
  // boundary gestures. SessionPaneView consumes it before publication.
  scrollKind: Extract<
    MessageStackScrollWriteKind,
    "incremental" | "page_jump" | "seek"
  >;
};

type MessageStackKeyboardEventLike = {
  altKey: boolean;
  ctrlKey: boolean;
  defaultPrevented: boolean;
  key: string;
  metaKey: boolean;
  shiftKey: boolean;
  target: EventTarget | null;
};

const MESSAGE_STACK_INTERACTIVE_TARGET_SELECTOR = [
  "button",
  "a[href]",
  "input",
  "textarea",
  "select",
  "summary",
  '[contenteditable]:not([contenteditable="false"])',
  '[role="button"]',
  '[role="checkbox"]',
  '[role="combobox"]',
  '[role="link"]',
  '[role="listbox"]',
  '[role="menuitem"]',
  '[role="menuitemcheckbox"]',
  '[role="menuitemradio"]',
  '[role="option"]',
  '[role="radio"]',
  '[role="slider"]',
  '[role="spinbutton"]',
  '[role="switch"]',
  '[role="tab"]',
  '[role="textbox"]',
  '[role="treeitem"]',
  '[role="grid"]',
  '[role="menu"]',
  '[role="menubar"]',
  '[role="radiogroup"]',
  '[role="toolbar"]',
  '[role="tree"]',
  "audio[controls]",
  "video[controls]",
].join(", ");

const MESSAGE_STACK_TEXT_ENTRY_INPUT_TYPES = new Set([
  "",
  "email",
  "password",
  "search",
  "tel",
  "text",
  "url",
]);

function resolveScopedInteractiveMessageStackTarget(
  target: EventTarget | null,
  scopeElement: Element | null,
) {
  if (
    !(target instanceof Element) ||
    !scopeElement ||
    target === scopeElement
  ) {
    return null;
  }

  const interactiveTarget = target.closest(
    MESSAGE_STACK_INTERACTIVE_TARGET_SELECTOR,
  );
  return interactiveTarget && scopeElement.contains(interactiveTarget)
    ? interactiveTarget
    : null;
}

function isInteractiveMessageStackScrollTarget(
  target: EventTarget | null,
  scopeElement: Element | null,
) {
  return resolveScopedInteractiveMessageStackTarget(target, scopeElement) !== null;
}

function isScopedContentEditableMessageStackTarget(
  target: EventTarget | null,
  scopeElement: Element | null,
) {
  if (!(target instanceof Node) || !scopeElement) {
    return false;
  }

  let current: Element | null =
    target instanceof Element ? target : target.parentElement;
  while (current && current !== scopeElement && scopeElement.contains(current)) {
    if (
      current instanceof HTMLElement &&
      (current.isContentEditable || current.contentEditable === "true")
    ) {
      return true;
    }
    if (current.hasAttribute("contenteditable")) {
      const contentEditable = current.getAttribute("contenteditable") ?? "";
      return contentEditable === "" || contentEditable.toLowerCase() === "true";
    }
    current = current.parentElement;
  }
  return false;
}

// Keyboard input is different from pointer ownership: buttons and links are
// interactive pointer targets, but browsers still route unhandled scroll keys
// from them to the nearest scrollable ancestor. Only native text-entry and
// editable targets consume those keys without moving the transcript.
export function messageStackTargetConsumesKey(
  target: EventTarget | null,
  scopeElement: Element | null,
  key: string,
) {
  if (isScopedContentEditableMessageStackTarget(target, scopeElement)) {
    return true;
  }
  const control = resolveScopedInteractiveMessageStackTarget(
    target,
    scopeElement,
  );
  if (!control) {
    return false;
  }
  // Native element default behavior wins over an author-supplied ARIA role:
  // role attributes change accessibility semantics, not browser key handling.
  if (
    control instanceof HTMLTextAreaElement ||
    control instanceof HTMLSelectElement
  ) {
    return true;
  }
  if (
    control instanceof HTMLButtonElement ||
    (control instanceof HTMLElement && control.tagName === "SUMMARY")
  ) {
    return key === " ";
  }
  if (control.localName.toLowerCase() === "a" && control.hasAttribute("href")) {
    // Native links activate with Enter. Scroll keys, including Space, continue
    // to the nearest scrollable ancestor and therefore belong to the transcript.
    return false;
  }
  if (
    (control.localName.toLowerCase() === "audio" ||
      control.localName.toLowerCase() === "video") &&
    control.hasAttribute("controls")
  ) {
    return true;
  }

  if (!(control instanceof HTMLInputElement)) {
    const role = control.getAttribute("role");
    if (role === "textbox") {
      return true;
    }
    if (role === "button" || role === "menuitem") {
      return key === " ";
    }
    if (role === "link") {
      return false;
    }
    if (
      role === "checkbox" ||
      role === "switch" ||
      role === "menuitemcheckbox" ||
      role === "menuitemradio"
    ) {
      return key === " ";
    }
    if (role === "radio") {
      return key === " " || key === "ArrowUp" || key === "ArrowDown";
    }
    if (role === "slider" || role === "spinbutton") {
      return (
        key === "ArrowUp" ||
        key === "ArrowDown" ||
        key === "Home" ||
        key === "End" ||
        key === "PageUp" ||
        key === "PageDown"
      );
    }
    if (
      role === "combobox" ||
      role === "listbox" ||
      role === "option" ||
      role === "tab" ||
      role === "treeitem"
    ) {
      return (
        key === " " ||
        key === "ArrowUp" ||
        key === "ArrowDown" ||
        key === "Home" ||
        key === "End" ||
        key === "PageUp" ||
        key === "PageDown"
      );
    }
    if (
      role === "grid" ||
      role === "menu" ||
      role === "menubar" ||
      role === "radiogroup" ||
      role === "toolbar" ||
      role === "tree"
    ) {
      return (
        key === "ArrowUp" ||
        key === "ArrowDown" ||
        key === "Home" ||
        key === "End"
      );
    }
    // Unknown/custom roles fail open to transcript scrolling.
    return false;
  }

  const inputType = control.type;
  if (inputType === "checkbox") {
    return key === " ";
  }
  if (inputType === "radio") {
    return key === " " || key === "ArrowUp" || key === "ArrowDown";
  }
  if (inputType === "range") {
    return (
      key === "ArrowUp" ||
      key === "ArrowDown" ||
      key === "Home" ||
      key === "End" ||
      key === "PageUp" ||
      key === "PageDown"
    );
  }
  if (
    ["button", "color", "file", "image", "reset", "submit"].includes(
      inputType,
    )
  ) {
    return key === " ";
  }
  if (MESSAGE_STACK_TEXT_ENTRY_INPUT_TYPES.has(inputType)) {
    // Single-line editors keep caret and text-entry keys, but browsers route
    // PageUp/PageDown to the nearest scrollable ancestor.
    return key !== "PageUp" && key !== "PageDown";
  }
  // Number/date/time-like controls own their arrow and boundary keys. Page
  // keys and Space have no native control action, so let the transcript's
  // deterministic scroll pipeline take pre-frame authority.
  return (
    key === "ArrowUp" ||
    key === "ArrowDown" ||
    key === "Home" ||
    key === "End"
  );
}

export function resolveMessageStackKeyboardScrollIntent(
  event: MessageStackKeyboardEventLike,
  scopeElement: Element | null,
  platform = detectBrowserPlatform(),
): MessageStackKeyboardScrollIntent | null {
  const isAppleMetaArrowBoundary =
    event.metaKey &&
    !event.altKey &&
    !event.ctrlKey &&
    !event.shiftKey &&
    isApplePlatform(platform) &&
    (event.key === "ArrowUp" || event.key === "ArrowDown");
  if (
    event.defaultPrevented ||
    event.altKey ||
    event.ctrlKey ||
    (event.metaKey && !isAppleMetaArrowBoundary) ||
    isMessageStackSelectionExtensionKey(event) ||
    messageStackTargetConsumesKey(event.target, scopeElement, event.key)
  ) {
    return null;
  }

  const direction =
    event.key === "ArrowUp" ||
    event.key === "PageUp" ||
    event.key === "Home" ||
    (event.key === " " && event.shiftKey)
      ? "up"
      : event.key === "ArrowDown" ||
          event.key === "PageDown" ||
          event.key === "End" ||
          event.key === " "
        ? "down"
        : null;
  if (!direction) {
    return null;
  }
  return {
    direction,
    scrollKind:
      event.key === "Home" || event.key === "End" || isAppleMetaArrowBoundary
        ? "seek"
        : event.key === "PageUp" ||
            event.key === "PageDown" ||
            event.key === " "
          ? "page_jump"
          : "incremental",
  };
}

export function isMessageStackSelectionExtensionKey(event: {
  ctrlKey: boolean;
  key: string;
  metaKey: boolean;
  shiftKey: boolean;
}) {
  // Shifted navigation belongs to browser selection extension, with one
  // deliberate exception: Ctrl/Cmd+Shift+ArrowUp/ArrowDown are pane boundary
  // shortcuts (resolvePaneScrollCommand maps Ctrl+Arrow to a boundary jump
  // and ignores Shift there), because the browser's own binding for them —
  // extend selection by paragraph — is not a transcript gesture anyone
  // relies on, while "jump to the very bottom" is. Ctrl/Cmd+Shift+Home/End
  // and Shift+PageUp/PageDown stay browser-owned: select-to-document-boundary
  // and select-by-page are standard selection gestures inside the transcript.
  if (!event.shiftKey) {
    return false;
  }
  if (event.key === "ArrowUp" || event.key === "ArrowDown") {
    return !event.ctrlKey && !event.metaKey;
  }
  return (
    event.key === "Home" ||
    event.key === "End" ||
    event.key === "PageUp" ||
    event.key === "PageDown"
  );
}

export function messageStackOwnsBodyKeyboardScroll(
  target: EventTarget | null,
  node: HTMLElement | null,
) {
  return Boolean(
    node &&
      target instanceof Node &&
      node.contains(target) &&
      !isInteractiveMessageStackScrollTarget(target, node),
  );
}

// Shared seam between pane-owned transcript scroll intent and the virtualizer's
// reconciliation path. Producers normally dispatch this immediately after any
// direct message-stack `scrollTop` / `scrollTo` write. `bottom_pin` tells the
// virtualizer an already-sticky programmatic restore should mount the bottom
// range without the boundary reveal loop. `bottom_boundary` asks the virtualizer
// to mount the bottom range first, then perform the scroll after the target
// pages exist. `bottom_follow` marks the pane's frame-by-frame programmatic
// follow; the pane and virtualizer keep bottom-stick state while those bounded
// writes pass through intermediate positions. `position_restore` preserves an
// explicitly detached saved viewport while virtualized geometry converges.
// `scrollSource: "user"` is reserved for direct
// pane writes that are synchronously caused by an input event; layout-effect
// restores and other programmatic writes should omit it so the virtualizer never
// calls `flushSync` from a React lifecycle.
export function notifyMessageStackScrollWrite(
  node: HTMLElement,
  detail?: MessageStackScrollWriteDetail,
) {
  clearMessageStackNativeScrollOwnership(node, "focus");
  syncThumbAfterScrollWrite(node);
  // A restored landing supersedes even a history-prefix correction whose
  // scroll is still queued. Short lists have no virtualizer to retire it.
  if (detail?.scrollKind === "position_restore") {
    clearMessageStackVirtualizerPositionCorrection(node);
  }
  node.dispatchEvent(
    new CustomEvent<MessageStackScrollWriteDetail>(
      MESSAGE_STACK_SCROLL_WRITE_EVENT,
      {
        detail,
      },
    ),
  );
}

// Keyboard ownership can remain with a transcript even when the key event
// itself targets document.body. Publish that intent on the real scroll node so
// pane persistence and virtualized layout arbitration observe it before the
// pane's immediate Arrow/Page write or any remaining browser-owned Space motion.
// History demand defers any resulting page request until a microtask, after all
// synchronous listeners (including virtualized layout arbitration) have seen
// this event. Listener registration order is therefore not an authority rule.
export function notifyMessageStackUserScrollIntent(
  node: HTMLElement,
  detail: MessageStackUserScrollIntentDetail,
) {
  // Intentionally non-bubbling: both the virtualizer and history-demand hooks
  // subscribe to the exact scroll node whose geometry produced `viewportCanMove`.
  node.dispatchEvent(
    new CustomEvent<MessageStackUserScrollIntentDetail>(
      MESSAGE_STACK_USER_SCROLL_INTENT_EVENT,
      { detail },
    ),
  );
}

export function writeMessageStackScrollTopImmediately(
  node: HTMLElement,
  top: number,
) {
  // A plain scrollTop assignment does not reliably take ownership from an
  // in-flight native smooth-scroll animation in Blink. Abort that animation
  // with an explicit auto landing before publishing the synchronous value
  // that scroll persistence and virtualizer reconciliation read back.
  if (typeof node.scrollTo === "function") {
    node.scrollTo({ top, behavior: "auto" });
  }
  node.scrollTop = top;
}

// Synchronous request seam for layout owners that need to preserve an existing
// bottom pin without becoming another transcript scroll writer. Requests may
// start on the message stack or bubble from a descendant layout owner;
// SessionPaneView handles them through its scroll authority, including explicit
// tail-follow intent, saved pane position, and virtualizer notification.
export function requestMessageStackBottomRepin(
  node: HTMLElement,
  options: MessageStackBottomRepinRequestOptions = {},
) {
  const detail: MessageStackBottomRepinRequestDetail = {
    authorityPresent: false,
    beforePaint: options.beforePaint === true,
  };
  node.dispatchEvent(
    new CustomEvent<MessageStackBottomRepinRequestDetail>(
      MESSAGE_STACK_BOTTOM_REPIN_REQUEST_EVENT,
      { bubbles: true, detail },
    ),
  );
  return detail.authorityPresent;
}
