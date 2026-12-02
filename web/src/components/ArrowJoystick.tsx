import { useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";
import type { PointerEvent as ReactPointerEvent } from "react";
import {
  DEFAULT_JOYSTICK_SPOT,
  JOYSTICK_ARROWS,
  JOYSTICK_EDGE_GAP_PX,
  JOYSTICK_FIRST_REPEAT_MS,
  JOYSTICK_LONG_PRESS_MS,
  JOYSTICK_SIZE_PX,
  joystickDirection,
  joystickRepeatMs,
  parseJoystickSpot,
  placeJoystick,
  snapJoystickSpot,
  type Direction,
  type JoystickSpot,
} from "../lib/arrowJoystick";
import { safeGetItem, safeSetItem } from "../lib/safeStorage";

// Per device, not synced: where the pad suits a thumb depends on the hand and the screen.
const SPOT_KEY = "aoe-arrow-joystick-spot";

// One spot for every pad: the agent and paired terminals stay mounted together. Storage is re-read when it changes;
// a spot it couldn't store is kept in memory.
const spotListeners = new Set<() => void>();
let savedSpot: { raw: string | null; spot: JoystickSpot } | null = null;
const readSpot = () => {
  const raw = safeGetItem(SPOT_KEY);
  if (savedSpot?.raw !== raw) savedSpot = { raw, spot: parseJoystickSpot(raw) ?? DEFAULT_JOYSTICK_SPOT };
  return savedSpot.spot;
};
const subscribeSpot = (listener: () => void) => {
  spotListeners.add(listener);
  return () => void spotListeners.delete(listener);
};
const saveSpot = (spot: JoystickSpot) => {
  safeSetItem(SPOT_KEY, JSON.stringify(spot));
  savedSpot = { raw: safeGetItem(SPOT_KEY), spot };
  spotListeners.forEach((listener) => listener());
};

const THUMB_TRAVEL_PX = 14;

const clampTravel = (v: number) => Math.max(-THUMB_TRAVEL_PX, Math.min(THUMB_TRAVEL_PX, v));

/**
 * Drag from the pad to send arrow keys; holding repeats faster the further the drag. A tap sends nothing. A
 * long-press picks it up instead, and on release it snaps to the nearer side edge and remembers the spot. Its
 * touches never reach the page, so a rightward drag cannot open the sidebar.
 */
export function ArrowJoystick({ onArrow }: { onArrow: (sequence: string) => void }) {
  const padRef = useRef<HTMLDivElement>(null);
  const onArrowRef = useRef(onArrow);
  useEffect(() => {
    onArrowRef.current = onArrow;
  }, [onArrow]);
  const originRef = useRef<{ x: number; y: number; pointerId: number; pointerType: string } | null>(null);
  const directionRef = useRef<Direction | null>(null);
  const distanceRef = useRef(0);
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const [thumb, setThumb] = useState<{ x: number; y: number } | null>(null);
  const longPressRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  // While moving: the pointer's offset inside the pad, and the pad's top-left in the terminal area.
  const grabRef = useRef<{ dx: number; dy: number } | null>(null);
  const [drag, setDrag] = useState<{ left: number; top: number } | null>(null);
  const dragRef = useRef(drag);
  const spot = useSyncExternalStore(subscribeSpot, readSpot);
  const [box, setBox] = useState<{ width: number; height: number } | null>(null);
  const boxRef = useRef(box);

  // The terminal area shrinks with the soft keyboard and on rotation; the stored spot is kept and re-placed.
  useEffect(() => {
    const area = padRef.current?.parentElement;
    if (!area || typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(([entry]) => {
      if (!entry) return;
      const next = { width: entry.contentRect.width, height: entry.contentRect.height };
      boxRef.current = next;
      setBox(next);
    });
    observer.observe(area);
    return () => observer.disconnect();
  }, []);

  const stopRepeat = useCallback(() => {
    if (timerRef.current) clearTimeout(timerRef.current);
    timerRef.current = null;
  }, []);

  const emit = useCallback((direction: Direction) => {
    navigator.vibrate?.(5);
    onArrowRef.current(JOYSTICK_ARROWS[direction]);
  }, []);

  // Each tick reads the current distance, so dragging further speeds up a repeat already running.
  const startRepeat = useCallback(() => {
    const tick = () => {
      const direction = directionRef.current;
      if (!direction) return;
      emit(direction);
      timerRef.current = setTimeout(tick, joystickRepeatMs(distanceRef.current));
    };
    timerRef.current = setTimeout(tick, JOYSTICK_FIRST_REPEAT_MS);
  }, [emit]);

  const endGesture = useCallback(() => {
    stopRepeat();
    if (longPressRef.current) clearTimeout(longPressRef.current);
    longPressRef.current = null;
    if (!originRef.current) return;
    originRef.current = null;
    directionRef.current = null;
    setThumb(null);
    // A move that ends any way snaps, so the pad never stays mid-screen.
    const dropped = dragRef.current;
    const area = boxRef.current;
    grabRef.current = null;
    dragRef.current = null;
    setDrag(null);
    if (!dropped || !area) return;
    const half = JOYSTICK_SIZE_PX / 2;
    const next = snapJoystickSpot({ x: dropped.left + half, y: dropped.top + half }, area);
    saveSpot(next);
  }, [stopRepeat]);

  const pickUp = useCallback(() => {
    longPressRef.current = null;
    const pad = padRef.current;
    const origin = originRef.current;
    const area = pad?.parentElement;
    if (!pad || !origin || !area || !boxRef.current) return;
    const padRect = pad.getBoundingClientRect();
    const areaRect = area.getBoundingClientRect();
    navigator.vibrate?.(10);
    grabRef.current = { dx: origin.x - padRect.left, dy: origin.y - padRect.top };
    const next = { left: padRect.left - areaRect.left, top: padRect.top - areaRect.top };
    dragRef.current = next;
    setDrag(next);
  }, []);
  useEffect(() => endGesture, [endGesture]);

  // iOS can drop a touch's pointerup and pointercancel, for example when a system gesture takes the finger
  // or the PWA is backgrounded mid-hold, so the window and page lifecycle also end the gesture.
  useEffect(() => {
    const onPointerEnd = (e: PointerEvent) => {
      if (originRef.current?.pointerId === e.pointerId) endGesture();
    };
    // A new primary pointer of the same type means no other such pointer is down, so a held gesture
    // lost its end event, even when the new press reuses its ID. Capture runs before the pad's own
    // pointerdown, which then starts fresh.
    const onPointerStart = (e: PointerEvent) => {
      if (e.isPrimary && e.pointerType === originRef.current?.pointerType) endGesture();
    };
    const onHidden = () => {
      if (document.visibilityState === "hidden") endGesture();
    };
    window.addEventListener("pointerdown", onPointerStart, true);
    window.addEventListener("pointerup", onPointerEnd, true);
    window.addEventListener("pointercancel", onPointerEnd, true);
    window.addEventListener("blur", endGesture);
    window.addEventListener("pagehide", endGesture);
    document.addEventListener("visibilitychange", onHidden);
    return () => {
      window.removeEventListener("pointerdown", onPointerStart, true);
      window.removeEventListener("pointerup", onPointerEnd, true);
      window.removeEventListener("pointercancel", onPointerEnd, true);
      window.removeEventListener("blur", endGesture);
      window.removeEventListener("pagehide", endGesture);
      document.removeEventListener("visibilitychange", onHidden);
    };
  }, [endGesture]);

  // The drawer swipe listens on window, so the pad's touches stop here.
  useEffect(() => {
    const pad = padRef.current;
    if (!pad) return;
    const stop = (e: TouchEvent) => e.stopPropagation();
    const types = ["touchstart", "touchmove", "touchend", "touchcancel"] as const;
    for (const type of types) pad.addEventListener(type, stop, { passive: true });
    return () => {
      for (const type of types) pad.removeEventListener(type, stop);
    };
  }, []);

  const onPointerDown = (e: ReactPointerEvent<HTMLDivElement>) => {
    if (originRef.current) return;
    e.currentTarget.setPointerCapture?.(e.pointerId);
    originRef.current = { x: e.clientX, y: e.clientY, pointerId: e.pointerId, pointerType: e.pointerType };
    directionRef.current = null;
    setThumb({ x: 0, y: 0 });
    longPressRef.current = setTimeout(pickUp, JOYSTICK_LONG_PRESS_MS);
  };

  const onPointerMove = (e: ReactPointerEvent<HTMLDivElement>) => {
    const origin = originRef.current;
    if (!origin || e.pointerId !== origin.pointerId) return;
    const grab = grabRef.current;
    const area = padRef.current?.parentElement;
    if (grab && area) {
      const areaRect = area.getBoundingClientRect();
      const next = { left: e.clientX - areaRect.left - grab.dx, top: e.clientY - areaRect.top - grab.dy };
      dragRef.current = next;
      setDrag(next);
      return;
    }
    const dx = e.clientX - origin.x;
    const dy = e.clientY - origin.y;
    setThumb({ x: clampTravel(dx), y: clampTravel(dy) });
    distanceRef.current = Math.max(Math.abs(dx), Math.abs(dy));
    const direction = joystickDirection(dx, dy);
    // Past the dead zone first, this gesture is an arrow drag and can't pick the pad up.
    if (direction && longPressRef.current) {
      clearTimeout(longPressRef.current);
      longPressRef.current = null;
    }
    if (direction === directionRef.current) return;
    stopRepeat();
    directionRef.current = direction;
    if (!direction) return;
    emit(direction);
    startRepeat();
  };

  const end = (e: ReactPointerEvent<HTMLDivElement>) => {
    if (originRef.current?.pointerId === e.pointerId) endGesture();
  };

  // Before the first measure, the stored spot from the corner; the box is measured on mount. A pad being moved is
  // drawn inside the area, which can shrink mid-move when the soft keyboard opens.
  const inside = (value: number, size: number) => Math.max(0, Math.min(size - JOYSTICK_SIZE_PX, value));
  const position =
    drag && box
      ? { left: inside(drag.left, box.width), top: inside(drag.top, box.height) }
      : (drag ?? (box ? placeJoystick(spot, box) : { [spot.side]: JOYSTICK_EDGE_GAP_PX, bottom: spot.bottom }));

  return (
    <div
      ref={padRef}
      role="group"
      aria-label="Arrow keys joystick"
      data-arrow-joystick
      data-moving={drag ? "true" : undefined}
      className={`absolute z-10 rounded-full bg-surface-800/90 border border-surface-700/30 backdrop-blur-sm flex items-center justify-center select-none [-webkit-touch-callout:none] ${
        drag
          ? "ring-2 ring-brand-500 shadow-xl"
          : "shadow-lg motion-safe:transition-[left,top] motion-safe:duration-150"
      }`}
      // No scroll, pinch, or double-tap zoom may start on the pad.
      style={{ touchAction: "none", width: JOYSTICK_SIZE_PX, height: JOYSTICK_SIZE_PX, ...position }}
      // Keep focus on the terminal input, so the keyboard stays as it was.
      onMouseDown={(e) => e.preventDefault()}
      onContextMenu={(e) => e.preventDefault()}
      onPointerDown={onPointerDown}
      onPointerMove={onPointerMove}
      onPointerUp={end}
      onPointerCancel={end}
      onLostPointerCapture={end}
    >
      <svg
        aria-hidden="true"
        width="40"
        height="40"
        viewBox="0 0 40 40"
        className="absolute text-text-muted"
        fill="currentColor"
      >
        <path d="M20 3l3 4h-6zM20 37l3-4h-6zM3 20l4-3v6zM37 20l-4-3v6z" />
      </svg>
      <span
        aria-hidden="true"
        className={`w-5 h-5 rounded-full ${thumb ? "bg-brand-500" : "bg-surface-600"}`}
        style={thumb ? { transform: `translate(${thumb.x}px, ${thumb.y}px)` } : undefined}
      />
    </div>
  );
}
