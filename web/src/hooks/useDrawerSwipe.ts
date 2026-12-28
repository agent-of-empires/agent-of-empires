import { useEffect } from "react";
import { shownModals } from "./useFocusTrap";
import { useLatestRef } from "./useLatestRef";

export type SwipeDirection = "left" | "right";
export type DrawerSwipeAction = "open-sidebar" | "close-sidebar" | "open-panels" | "close-panels" | "settings-back";

export interface DrawerSwipeState {
  sidebarOpen: boolean;
  panelsOpen: boolean;
  panelsAvailable: boolean;
  settingsOpen: boolean;
}

/** A drawer opens with a swipe away from its edge and closes with a swipe back toward it: the session drawer
 *  is on the left, the panels on the right, and one is open at a time. Settings has neither: a right swipe goes back. */
export function drawerSwipeAction(dir: SwipeDirection, s: DrawerSwipeState): DrawerSwipeAction | null {
  if (s.settingsOpen) return dir === "right" ? "settings-back" : null;
  if (s.panelsOpen) return dir === "right" ? "close-panels" : null;
  if (s.sidebarOpen) return dir === "left" ? "close-sidebar" : null;
  if (dir === "right") return "open-sidebar";
  return s.panelsAvailable ? "open-panels" : null;
}

// iOS reserves these strips for system back and forward navigation.
const SYSTEM_EDGE_GUARD_PX = 32;
const THRESHOLD_PX = 90;
const VERTICAL_CANCEL_PX = 16;
const MOBILE_BREAKPOINT = 768;
// A touch that stays within the slop this long is a hold (drag-and-drop,
// long-press), not a swipe. Matches the dnd-kit touch activation constraint.
const HOLD_SLOP_PX = 8;
const HOLD_MS = 150;
// A tracked drag settles open past this share of the drawer, or on a flick this fast (px/ms) its way.
const SETTLE_SHARE = 0.35;
const FLICK_PX_PER_MS = 0.5;

/** Which swipe directions a horizontal scroller or a slider under the touch would consume. */
function scrollRoom(path: EventTarget[]): Record<SwipeDirection, boolean> {
  const room = { left: false, right: false };
  for (const node of path) {
    if (node instanceof HTMLInputElement && node.type === "range") return { left: true, right: true };
    if (!(node instanceof HTMLElement) || node.scrollWidth <= node.clientWidth) continue;
    const { overflowX } = getComputedStyle(node);
    if (overflowX !== "auto" && overflowX !== "scroll") continue;
    // A left swipe scrolls toward the end, a right swipe back toward the start.
    if (node.scrollLeft + node.clientWidth < node.scrollWidth - 1) room.left = true;
    if (node.scrollLeft > 0) room.right = true;
  }
  return room;
}

export type DrawerPhase = "start" | "move" | "end" | "cancel";

/** A touch sample in viewport CSS pixels. Native listeners and a plugin page share one tracker. */
export interface DrawerSample {
  phase: DrawerPhase;
  x: number;
  y: number;
  /** When the touch happened, in ms on the sender's own clock. */
  time: number;
  roomLeft: boolean;
  roomRight: boolean;
  selection: boolean;
}

interface TrackedSample extends DrawerSample {
  fromPage: boolean;
  touches: number;
}

type EngageListener = () => void;

const engageListeners = new Set<EngageListener>();
let activeFeed: ((sample: TrackedSample) => void) | null = null;

/** Notified when a finger-drag starts or a threshold swipe fires, so a page can blur its field. */
export function subscribeDrawerEngage(listener: EngageListener): () => void {
  engageListeners.add(listener);
  return () => engageListeners.delete(listener);
}

function notifyEngage() {
  for (const listener of engageListeners) listener();
}

/** Feeds a page's sample, in viewport coordinates. */
export function feedDrawerSwipe(sample: DrawerSample) {
  activeFeed?.({ ...sample, fromPage: true, touches: 1 });
}

/**
 * Mobile horizontal swipes that open and close the side drawers. With `onTrack`, the sidebar drawer follows the
 * finger: `onTrack(dx, open)` on every move and `onTrack(null, open)` on release, and the action is decided then.
 */
export function useDrawerSwipe(
  state: DrawerSwipeState,
  onAction: (action: DrawerSwipeAction) => void,
  onTrack?: (dx: number | null, open: boolean) => void,
) {
  const latestState = useLatestRef(state);
  const latestOnAction = useLatestRef(onAction);
  const latestOnTrack = useLatestRef(onTrack);

  useEffect(() => {
    let startX = 0;
    let startY = 0;
    let startTime = 0;
    let moved = false;
    let tracking = false;
    let startedByPage = false;
    // A sidebar drag that follows the finger, once its direction is known.
    let dragging: { open: boolean; dx: number; at: number; velocity: number } | null = null;
    let room: Record<SwipeDirection, boolean> = { left: false, right: false };

    const dismissFocus = () => {
      if (document.activeElement instanceof HTMLElement) document.activeElement.blur();
      notifyEngage();
    };

    const settleDrag = (commit: boolean) => {
      tracking = false;
      if (!dragging) return;
      const { open, dx, velocity } = dragging;
      dragging = null;
      latestOnTrack.current?.(null, open);
      if (!commit) return;
      // The drawer's width, as --aoe-drawer-w sets it.
      const width = Math.min(window.innerWidth * 0.85, 400);
      // Toward the open side is positive for a left drawer.
      const settledOpen =
        velocity > FLICK_PX_PER_MS
          ? true
          : velocity < -FLICK_PX_PER_MS
            ? false
            : (open ? width : 0) + dx > width * SETTLE_SHARE;
      if (settledOpen !== open) latestOnAction.current(settledOpen ? "open-sidebar" : "close-sidebar");
    };

    const onStart = (sample: TrackedSample, path?: EventTarget[]) => {
      tracking = false;
      // A second finger still ends on touchend. Only a new accepted touch settles the drag it replaces.
      if (window.innerWidth >= MOBILE_BREAKPOINT || sample.touches !== 1 || sample.selection) return;
      if (sample.x <= SYSTEM_EDGE_GUARD_PX || sample.x >= window.innerWidth - SYSTEM_EDGE_GUARD_PX) return;
      if (latestState.current.settingsOpen && shownModals().length > 0) return;
      if (dragging) settleDrag(true);
      tracking = true;
      startedByPage = sample.fromPage;
      dragging = null;
      if (path) {
        const scrolled = scrollRoom(path);
        room = { left: scrolled.left, right: scrolled.right };
      } else {
        room = { left: sample.roomLeft, right: sample.roomRight };
      }
      startX = sample.x;
      startY = sample.y;
      startTime = sample.time;
      moved = false;
    };

    const onMove = (sample: TrackedSample) => {
      if (!tracking) return;
      if (sample.selection) {
        tracking = false;
        return;
      }
      const dx = sample.x - startX;
      const dy = sample.y - startY;
      if (!moved && Math.max(Math.abs(dx), Math.abs(dy)) > HOLD_SLOP_PX) {
        moved = true;
        if (sample.time - startTime >= HOLD_MS) {
          tracking = false;
          return;
        }
      }
      if (dragging) {
        dragging.velocity = (dx - dragging.dx) / Math.max(1, sample.time - dragging.at);
        dragging.dx = dx;
        dragging.at = sample.time;
        latestOnTrack.current?.(dx, dragging.open);
        return;
      }
      const s = latestState.current;
      const track = latestOnTrack.current;
      if (track && moved && Math.abs(dx) > HOLD_SLOP_PX && Math.abs(dx) > Math.abs(dy) && !s.panelsOpen) {
        const dir = dx > 0 ? "right" : "left";
        const action = drawerSwipeAction(dir, s);
        if (!room[dir] && (action === "open-sidebar" || action === "close-sidebar")) {
          dismissFocus();
          dragging = { open: s.sidebarOpen, dx, at: sample.time, velocity: 0 };
          track(dx, dragging.open);
          return;
        }
      }
      if (Math.abs(dx) > THRESHOLD_PX && Math.abs(dx) > Math.abs(dy)) {
        tracking = false;
        const dir = dx > 0 ? "right" : "left";
        if (room[dir]) return;
        const action = drawerSwipeAction(dir, latestState.current);
        if (!action) return;
        // A dialog can open after the touch was accepted.
        if (action === "settings-back" && shownModals().length > 0) return;
        // Dismiss the on-screen keyboard so it does not cover the drawer.
        dismissFocus();
        latestOnAction.current(action);
      } else if (Math.abs(dy) > Math.abs(dx) && Math.abs(dy) > VERTICAL_CANCEL_PX) {
        tracking = false;
      }
    };

    const accept = (sample: TrackedSample, path?: EventTarget[]) => {
      // A page and the window each steer only their own touch, on their own clock, so a frame opening or closing
      // leaves a native drag alone.
      if (sample.phase !== "start" && sample.fromPage !== startedByPage) return;
      if (sample.phase === "start") onStart(sample, path);
      else if (sample.phase === "move") onMove(sample);
      else settleDrag(sample.phase === "end");
    };

    const sampleFrom = (phase: DrawerPhase, e: TouchEvent): TrackedSample => {
      const t = e.touches[0];
      return {
        phase,
        x: t?.clientX ?? 0,
        y: t?.clientY ?? 0,
        roomLeft: false,
        roomRight: false,
        selection: document.getSelection()?.isCollapsed === false,
        fromPage: false,
        touches: e.touches.length,
        time: performance.now(),
      };
    };

    let unwatchTarget: (() => void) | null = null;
    const clearTargetWatch = () => {
      unwatchTarget?.();
      unwatchTarget = null;
    };
    const onTouchEnd = (e: Event) => {
      clearTargetWatch();
      // A finger on the dashboard may lift while another drags inside a page.
      if (!startedByPage) settleDrag(e.type !== "touchcancel");
    };
    const onTouchStart = (e: TouchEvent) => {
      clearTargetWatch();
      accept(sampleFrom("start", e), e.composedPath());
      // Removing the touched node stops the event from reaching window.
      const target = e.composedPath()[0];
      if (!target || target === window) return;
      target.addEventListener("touchend", onTouchEnd);
      target.addEventListener("touchcancel", onTouchEnd);
      unwatchTarget = () => {
        target.removeEventListener("touchend", onTouchEnd);
        target.removeEventListener("touchcancel", onTouchEnd);
      };
    };
    const onTouchMove = (e: TouchEvent) => accept(sampleFrom("move", e));

    activeFeed = accept;
    window.addEventListener("touchstart", onTouchStart, { passive: true });
    window.addEventListener("touchmove", onTouchMove, { passive: true });
    window.addEventListener("touchend", onTouchEnd, { passive: true });
    window.addEventListener("touchcancel", onTouchEnd, { passive: true });
    return () => {
      if (activeFeed === accept) activeFeed = null;
      clearTargetWatch();
      window.removeEventListener("touchstart", onTouchStart);
      window.removeEventListener("touchmove", onTouchMove);
      window.removeEventListener("touchend", onTouchEnd);
      window.removeEventListener("touchcancel", onTouchEnd);
    };
  }, [latestState, latestOnAction, latestOnTrack]);
}
