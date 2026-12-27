import { useCallback, useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { CSSProperties, RefObject } from "react";
import type { AnsiSegment } from "../lib/ansi";
import {
  LineParseCache,
  linkifyLine,
  linkifyWrappedRuns,
  lineText,
  textWidth,
  wrapLine,
  type WrappedRunCache,
} from "../lib/liveTermLines";
import { cursorLineIndex, pointerPaneCell, unwrapPointer } from "../lib/liveMouse";
import type { LiveFrame, LiveStats } from "../hooks/useLiveTerminal";
import { useWebSettings } from "../hooks/useWebSettings";
import { useIsCoarsePointer } from "../hooks/useIsCoarsePointer";
import { useTerminalGestureBoundary } from "../hooks/useTerminalGestureBoundary";
import { useSelectionHold } from "../hooks/useSelectionHold";
import {
  anchoredScrollTop,
  FrameTimingProbe,
  mountedBlocks,
  scrollAnchor,
  type RowLayout,
} from "./live-terminal/pacing";
import { FORWARD_TOUCH_GAIN, useForwardInput } from "./live-terminal/useForwardInput";
import { ForwardScrollbar } from "./live-terminal/ForwardScrollbar";
import { FORWARD_SCROLLBAR_WIDTH_PX, forwardPageNotches } from "../lib/forwardScrollbar";
import { Row } from "./live-terminal/TermRow";
import { rowHeight } from "./live-terminal/rowHeight";
import { DEFAULT_TERMINAL_FONT_NAME, terminalFontStack, terminalLineRatio } from "../lib/terminalFonts";
import { LIVE_WINDOW_SCREENS, useLiveEdgeScroll } from "./live-terminal/useLiveEdgeScroll";
import { useTerminalInput } from "./live-terminal/useTerminalInput";
import { selectedTerminalText, useShiftSelection } from "./live-terminal/useShiftSelection";
import { InputTraceOverlay } from "./live-terminal/InputTraceOverlay";
import { useLiveDebug } from "../lib/liveDebug";
import { StrokeIcon } from "./icons";

// Renders a tmux pane from streamed `capture-pane` frames (src/server/live_ws.rs) as DOM text in a natively
// scrolling container.

const MIN_FONT_SIZE = 6;
const MAX_FONT_SIZE = 28;
const RESIZE_DEBOUNCE_MS = 150;
/** How long the trimmed row count must stay lower before shrinking; outlasts a stalled stream's spinner gaps. */
const SHRINK_DELAY_MS = 1500;
/** Release velocities (px/ms): below the minimum a drag stops dead; the cap keeps a flick a small continuation. */
const FLICK_MIN_VELOCITY = 0.3;
const FLICK_MAX_VELOCITY = 1.5;
/** A lift this long (ms) after the last move does not coast. */
const FLICK_MAX_PAUSE_MS = 80;
const FLICK_VELOCITY_WINDOW_MS = 100;
/** A forward-mode touch that stays within this travel (px) and time (ms) is a click, not a swipe. */
const TAP_SLOP_PX = 8;
const TAP_MAX_MS = 350;

const isLink = (target: EventTarget) => !!(target as Element).closest?.("a[href]");

export interface MobileLiveTerminalProps {
  readOnly: boolean;
  frame: LiveFrame | null;
  /** Wire counters for the debug overlay. */
  liveStats?: LiveStats;
  transport?: "grid" | "snapshot" | null;
  /** Arms the parent's gesture-bound clipboard write before an agent selection release crosses the socket. */
  armAgentClipboard?: () => void;
  connected: boolean;
  /** This view sizes the pane; in any other the pane's width is unknown. */
  isOwner: boolean;
  active: boolean;
  /** Off the live edge: the capture window is widened and the jump-to-latest button shows. */
  reading: boolean;
  sendResize: (cols: number, rows: number) => void;
  setWindow: (lines: number) => void;
  setCadence: (fast: boolean) => void;
  enterReading: (rows: number) => void;
  returnToLive: (rows: number) => void;
  /** Returns whether the pane will receive the data. */
  sendData: (data: string) => boolean;
  sendPaste: (text: string, submit: boolean) => boolean;
  /** Uploads a pasted image and resolves to a path the pane can read, or null. */
  uploadPastedImage: (file: File, canWrite: () => boolean) => Promise<string | null>;
  /** Captures this gesture's policy/terminal identity before any asynchronous work. */
  captureWriteAdmission: () => () => boolean;
  /** Takes a plain Tab from either input instead of the pane when it returns true. */
  onTabEscape?: () => boolean;
  forwardWheel: (up: boolean, sgr: boolean, col: number, row: number, count?: number) => void;
  forwardButton: (
    baseButton: number,
    release: boolean,
    motion: boolean,
    sgr: boolean,
    col: number,
    row: number,
  ) => void;
  /** Virtual Ctrl modifier from the mobile toolbar. */
  ctrlActiveRef: RefObject<boolean>;
  clearCtrl: () => void;
  inputRef: RefObject<HTMLTextAreaElement | null>;
  /** On touch devices input focus means the soft keyboard is up. */
  onInputFocusChange: (focused: boolean) => void;
  /** An agent's chat: a short screen bottom-aligns and a sent line puts the soft keyboard away. A paired shell
   *  behaves like a normal terminal, keeping the keyboard up until the user closes it. */
  chatStyle: boolean;
  /** The soft keyboard occludes the viewport; defers the row latch so keyboard-shrunk rows never reach tmux. */
  keyboardOpen: boolean;
  /** Height a key row that comes and goes with the keyboard takes from the pane while shown; the grid adds it back,
   *  so showing or hiding the row never changes what tmux gets. */
  transientRowHeight?: number;
  /** App's keyboard proxy holds focus for this terminal, as auto-open leaves it after a Session tap. */
  onProxyFocusChange?: (focused: boolean) => void;
  /** Names where typing goes, for a screen reader on the focused hidden input. */
  inputDescription?: string;
}

/** Heights behind the iOS standalone bottom band: the app root should reach `screen` in portrait. */
function viewportDebugLine(): string {
  const html = document.documentElement;
  const root = document.getElementById("root")?.getBoundingClientRect().bottom ?? 0;
  const inset = getComputedStyle(html).getPropertyValue("--safe-area-bottom").trim();
  const flags = html.hasAttribute("data-ios-standalone") ? "data-ios-standalone" : "";
  return `vp inner=${innerHeight} vv=${Math.round(visualViewport?.height ?? 0)} root=${Math.round(root)} screen=${screen.height} sab=${inset} ${flags}`;
}

/** A frame's rows; `lines` is authoritative when present, and `content` ends with a newline that is not a row. */
function frameLines(frame: LiveFrame): string[] {
  if (frame.lines) return frame.lines;
  const content = frame.content.endsWith("\n") ? frame.content.slice(0, -1) : frame.content;
  return content.split("\n");
}

type FlickSample = { x: number; y: number; t: number };

function pushFlickSample(samples: FlickSample[], sample: FlickSample) {
  samples.push(sample);
  while (samples.length > 1 && sample.t - samples[0]!.t > FLICK_VELOCITY_WINDOW_MS) samples.shift();
}

export function MobileLiveTerminal({
  readOnly,
  frame: streamFrame,
  liveStats,
  transport,
  armAgentClipboard,
  connected,
  isOwner,
  active,
  reading,
  sendResize,
  setWindow,
  setCadence,
  enterReading,
  returnToLive,
  sendData: sendDataRaw,
  sendPaste,
  uploadPastedImage,
  captureWriteAdmission,
  onTabEscape,
  forwardWheel,
  forwardButton,
  ctrlActiveRef,
  clearCtrl,
  inputRef,
  onInputFocusChange,
  chatStyle,
  keyboardOpen,
  transientRowHeight = 0,
  onProxyFocusChange,
  inputDescription,
}: MobileLiveTerminalProps) {
  const inputDescriptionId = useId();
  const { settings, update } = useWebSettings();
  const coarse = useIsCoarsePointer();
  const fontKey = coarse ? "mobileFontSize" : "desktopFontSize";
  const configuredFontSize = settings[fontKey];
  const fontFamily = terminalFontStack(settings.terminalFontFamily);
  const [focused, setFocused] = useState(false);
  const [fontSize, setFontSize] = useState(() => configuredFontSize);
  // Adopt a changed setting during render; a pinch drives fontSize live without touching the setting.
  const [lastConfiguredFontSize, setLastConfiguredFontSize] = useState(configuredFontSize);
  if (configuredFontSize !== lastConfiguredFontSize) {
    setLastConfiguredFontSize(configuredFontSize);
    setFontSize(configuredFontSize);
  }
  const scrollerRef = useRef<HTMLDivElement>(null);

  // The pane width last sent when each frame came: a resize shows only in a later frame.
  const [paneCols, setPaneCols] = useState(0);
  // Another view may have sized a frame that came before control changed hands, so its width is unknown from then on.
  const [control, setControl] = useState({
    isOwner,
    frameBefore: null as LiveFrame | null,
    frameCols: new WeakMap<LiveFrame, number>(),
  });
  if (control.isOwner !== isOwner) setControl({ isOwner, frameBefore: streamFrame, frameCols: new WeakMap() });
  const { frameBefore, frameCols } = control;
  if (isOwner && streamFrame && streamFrame !== frameBefore && paneCols > 0 && !frameCols.has(streamFrame))
    frameCols.set(streamFrame, paneCols);
  // A selection holds the painted frame.
  const absorbExposedHistory = useCallback(
    (held: LiveFrame | null, next: LiveFrame | null) => {
      if (!reading || !held || !next) return null;
      const heldLines = frameLines(held);
      const nextLines = frameLines(next);
      const older = held.history - heldLines.length - (next.history - nextLines.length);
      // A frame too short for the whole prefix (scrollback cleared mid-selection) would refold forever.
      if (older <= 0 || older > nextLines.length) return null;
      const wrapped = (next.wrapped ?? []).filter((i) => i < older).concat((held.wrapped ?? []).map((i) => i + older));
      const merged = { ...held, lines: nextLines.slice(0, older).concat(heldLines), wrapped };
      const cols = frameCols.get(held);
      if (cols) frameCols.set(merged, cols);
      return merged;
    },
    [reading, frameCols],
  );
  const shiftSelect = useShiftSelection(scrollerRef);
  // Held from a Shift press, so no repaint moves the pressed text before the drag reaches it.
  const { value: frame, held: selectionHeld } = useSelectionHold(
    streamFrame,
    scrollerRef,
    absorbExposedHistory,
    shiftSelect.pressing,
  );

  const lineH = rowHeight(fontSize, terminalLineRatio(settings.terminalFontFamily));
  // Glyph advance measured in the scroller after fonts load, so cols sent to tmux match the real font.
  const measureRef = useRef<HTMLSpanElement>(null);
  const [charW, setCharW] = useState(() => fontSize * 0.6);
  const remeasure = useCallback(() => {
    const w = (measureRef.current?.getBoundingClientRect().width ?? 0) / 20;
    if (w > 0) setCharW((prev) => (Math.abs(prev - w) > 0.01 ? w : prev));
  }, []);
  useLayoutEffect(() => {
    remeasure();
  }, [remeasure, fontSize, fontFamily]);
  useEffect(() => {
    const fonts = (document as Document & { fonts?: FontFaceSet }).fonts;
    // No FontFaceSet in jsdom; the layout-effect measure stands. A bundled face only starts loading once used, after
    // the layout-effect measure, so wait for that face rather than `ready`, which may already have settled.
    if (!fonts?.load) return;
    let live = true;
    const family = settings.terminalFontFamily || DEFAULT_TERMINAL_FONT_NAME;
    void fonts
      .load(`16px "${family}"`)
      // A failed face still renders the fallback, which needs measuring too.
      .catch(() => undefined)
      .then(() => fonts.ready)
      .then(() => {
        if (live) remeasure();
      })
      .catch(() => {});
    return () => {
      live = false;
    };
  }, [remeasure, settings.terminalFontFamily]);

  const rowsRef = useRef(0);
  const readingRef = useRef(reading);
  useEffect(() => {
    readingRef.current = reading;
  }, [reading]);
  // Unchanged lines keep their parse and wrap identity across frames, so memoized rows skip them.
  const [parseCache] = useState(() => new LineParseCache());
  const lines = useMemo(() => (frame ? parseCache.lines(frame.lines ?? frame.content) : []), [frame, parseCache]);
  // Columns rendered at; wrapping keeps a frame readable when another client widened the window.
  const [renderCols, setRenderCols] = useState(0);
  const [wrapCache] = useState(
    () => new WeakMap<AnsiSegment[], { cols: number; rows: AnsiSegment[][]; key: string }>(),
  );
  const [runCache] = useState((): WrappedRunCache => new WeakMap());
  const rowCols = frame ? frameCols.get(frame) : undefined;
  const visual = useMemo(() => {
    const cols = renderCols > 0 ? renderCols : Number.POSITIVE_INFINITY;
    const rows: AnsiSegment[][] = [];
    const lineStartRow: number[] = new Array(lines.length);
    const keys: string[] = new Array(lines.length);
    const source: Array<{ line: number; wrap: number }> = [];
    // Wrapped runs link as one line; a run's rows keep their identity while its lines do.
    const runs = linkifyWrappedRuns(lines, frame?.wrapped, runCache, rowCols || cols);
    for (let i = 0; i < lines.length; i++) {
      const line = lines[i]!;
      const run = runs.get(i);
      const unwrapped = run ?? line;
      let wrapped = wrapCache.get(unwrapped);
      if (!wrapped || wrapped.cols !== cols) {
        // Plain text, so the anchor matches a line whichever producer encoded its style.
        wrapped = { cols, rows: wrapLine(run ?? linkifyLine(line), cols), key: lineText(line).trimEnd() };
        wrapCache.set(unwrapped, wrapped);
      }
      lineStartRow[i] = rows.length;
      keys[i] = wrapped.key;
      wrapped.rows.forEach((row, wrap) => {
        rows.push(row);
        source.push({ line: i, wrap });
      });
    }
    const screenStart = Math.max(0, lines.length - (frame?.rows ?? 0));
    return { keys, rows, lineStartRow, source, screenStart };
  }, [lines, frame?.rows, frame?.wrapped, rowCols, renderCols, wrapCache, runCache]);
  const screenRows = frame?.rows ?? 0;
  const spacerLines = Math.max(0, (frame?.history ?? 0) - Math.max(0, lines.length - screenRows));
  // A full-screen mouse app's scrollback is not capturable: no spacer, no native scroll, wheels go to the app.
  const altScreen = frame?.altScreen ?? false;
  const forwardMode = !readOnly && altScreen && (frame?.mouse ?? false);
  const effectiveSpacerLines = forwardMode ? 0 : spacerLines;
  // Gestures yield to a selection so WebKit can drag its handles; the layout keeps `forwardMode` so row keys hold.
  const { forwardModeRef, mouseSgrRef } = useTerminalGestureBoundary({
    scrollerRef,
    forwardMode: forwardMode && !selectionHeld,
    mouseSgr: frame?.mouseSgr ?? false,
  });
  const forwardGestures = forwardMode && !selectionHeld;
  // Reserved on `forwardMode`, not `forwardGestures`, so a selection never resizes the pane.
  const showScrollbar = settings.showForwardScrollbar && forwardMode && !coarse;
  const touchForwardYRef = useRef<number | null>(null);
  // WebKit may synthesize a click after a custom forward-mode drag; a moved touch must not raise the keyboard.
  const touchStartRef = useRef<{ x: number; y: number; t: number } | null>(null);
  const suppressTouchClickRef = useRef(false);
  useEffect(() => {
    rowsRef.current = screenRows || rowsRef.current;
  }, [screenRows]);

  const lastNonBlankRow = useMemo(() => {
    for (let i = visual.rows.length - 1; i >= 0; i--) {
      if (visual.rows[i]!.some((s) => s.text.trim() !== "")) return i;
    }
    return -1;
  }, [visual]);

  // Rows to render at the live edge: grows at once, shrinks only after SHRINK_DELAY_MS, so trimming trailing
  // blanks for bottom alignment does not bounce with a spinner on the last row.
  const [renderRowCount, setRenderRowCount] = useState(0);
  const shrinkTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const rowTargetRef = useRef(0);
  useEffect(() => {
    const target = Math.max(0, lastNonBlankRow + 1);
    rowTargetRef.current = target;
    setRenderRowCount((current) => {
      if (target >= current) {
        if (shrinkTimerRef.current) clearTimeout(shrinkTimerRef.current);
        shrinkTimerRef.current = null;
        return target;
      }
      shrinkTimerRef.current ??= setTimeout(() => {
        shrinkTimerRef.current = null;
        // Rows may have arrived since this was scheduled; trim to the rows there now.
        setRenderRowCount(rowTargetRef.current);
      }, SHRINK_DELAY_MS);
      return current;
    });
  }, [lastNonBlankRow]);
  useEffect(
    () => () => {
      if (shrinkTimerRef.current) clearTimeout(shrinkTimerRef.current);
    },
    [],
  );

  // Scroller position driving row virtualization.
  const [view, setView] = useState({ top: 0, height: 0 });
  const syncView = useCallback(() => {
    const el = scrollerRef.current;
    if (!el) return;
    if (el.scrollLeft !== 0) el.scrollLeft = 0;
    setView((prev) =>
      prev.top === el.scrollTop && prev.height === el.clientHeight
        ? prev
        : { top: el.scrollTop, height: el.clientHeight },
    );
  }, []);

  // The cursor's visual row and column at the live edge, and its pixel top for the keyboard anchor.
  const live = useMemo(() => {
    const none = { row: -1, col: -1, top: null as number | null };
    const cursor = !reading ? (frame?.cursor ?? null) : null;
    if (!cursor) return none;
    const lineIdx = cursorLineIndex(lines.length, screenRows, cursor.y);
    const baseRow = lineIdx < 0 || lineIdx >= lines.length ? -1 : (visual.lineStartRow[lineIdx] ?? -1);
    if (baseRow < 0) return none;
    const cols = renderCols > 0 ? renderCols : Number.POSITIVE_INFINITY;
    const row = baseRow + (Number.isFinite(cols) ? Math.floor(cursor.x / cols) : 0);
    // An agent may park the hardware cursor in blank rows below its UI; its own caret stays visible instead.
    if (row > lastNonBlankRow) return none;
    const col = Number.isFinite(cols) ? cursor.x % cols : cursor.x;
    return { row, col, top: (effectiveSpacerLines + row) * lineH };
  }, [reading, frame, lines.length, screenRows, visual, renderCols, effectiveSpacerLines, lineH, lastNonBlankRow]);

  // One view sync per painted frame; scroll events fire per pixel.
  const viewSyncRafRef = useRef(0);
  const scheduleViewSync = useCallback(() => {
    if (viewSyncRafRef.current !== 0) return;
    viewSyncRafRef.current = requestAnimationFrame(() => {
      viewSyncRafRef.current = 0;
      syncView();
    });
  }, [syncView]);
  useEffect(() => () => cancelAnimationFrame(viewSyncRafRef.current), []);

  const {
    touchActiveRef,
    latchRef,
    cursorAnchorRef,
    liveDetachedRef,
    forceLiveRef,
    liveScrollTarget,
    pinIfWasAtBottom,
    atBottom,
    onScroll,
    jumpToLatest,
  } = useLiveEdgeScroll({
    scrollerRef,
    lineH,
    rowsRef,
    reading,
    enterReading,
    returnToLive,
    forwardModeRef,
    scheduleViewSync,
  });

  // A tap raises the keyboard; focus() must stay synchronous for iOS. A click ending a selection is left alone.
  const focusInputOnTap = useCallback(
    (e: React.MouseEvent) => {
      if (readOnly) return;
      if (suppressTouchClickRef.current) {
        suppressTouchClickRef.current = false;
        return;
      }
      if (coarse && isLink(e.target)) return;
      if (document.activeElement === inputRef.current) return;
      const sel = window.getSelection();
      if (sel && !sel.isCollapsed) return;
      inputRef.current?.focus();
    },
    [inputRef, readOnly, coarse],
  );

  // A viewport point as a 1-based pane-0 cell, measured from the (possibly bottom-aligned) rendered content.
  const pointerCell = useCallback(
    (clientX: number, clientY: number) => {
      const el = scrollerRef.current;
      if (!el || charW <= 0 || lineH <= 0) return { col: 1, row: 1 };
      const r = el.getBoundingClientRect();
      const gridTop = el.querySelector<HTMLElement>("[data-live-content]")?.getBoundingClientRect().top ?? r.top;
      // An unsplit frame sends no width, and the pane may be wider than the wrapped render, so columns go unclamped.
      const pane0 = frame?.pane0 ?? {
        cols: Number.POSITIVE_INFINITY,
        rows: Math.max(1, screenRows || rowsRef.current),
      };
      const visualCol = Math.floor((clientX - r.left) / charW) + 1;
      const visualRow = Math.floor((clientY - gridTop) / lineH) - effectiveSpacerLines;
      const rowWidth = (i: number) => visual.rows[i]!.reduce((n, s) => n + textWidth(s.text), 0);
      const screenTopLine = Math.max(0, lines.length - screenRows);
      const { compositeRow, compositeCol } = unwrapPointer(
        visualRow,
        visualCol,
        visual.source,
        rowWidth,
        screenTopLine,
      );
      return pointerPaneCell(compositeCol, compositeRow, pane0);
    },
    [charW, lineH, screenRows, effectiveSpacerLines, lines.length, visual, frame?.pane0],
  );
  // Touch wheels report at pane 0's middle row: position-aware apps ignore wheels over their input box.
  const inputPaneMiddleRow = useCallback(
    () => Math.max(1, Math.round((frame?.pane0?.rows ?? rowsRef.current) / 2)),
    [frame?.pane0?.rows],
  );

  const inputPaneMiddleCol = useCallback(
    () => Math.max(1, Math.round((frame?.pane0?.cols ?? renderCols) / 2)),
    [frame?.pane0?.cols, renderCols],
  );

  const forward = useForwardInput({
    streamFrame,
    lineH,
    rowsRef,
    forwardModeRef,
    mouseSgrRef,
    pointerCell,
    inputPaneMiddleRow,
    inputPaneMiddleCol,
    forwardWheel,
    forwardButton,
    inputRef,
    armAgentClipboard,
  });
  const { wheelAccumRef, enqueueTouchWheelDelta, cancelTouchWheelQueue, startMomentum, stopMomentum } = forward;
  const pageNotches = useCallback(
    () => forwardPageNotches(frame?.pane0?.rows ?? rowsRef.current),
    [frame?.pane0?.rows],
  );
  // Recent drag samples for the release velocity.
  const flickSamplesRef = useRef<FlickSample[]>([]);
  // Every input path funnels through here, so typing interrupts a coast instead of queueing behind it.
  const sendData = useCallback(
    (data: string) => {
      stopMomentum();
      cancelTouchWheelQueue();
      return sendDataRaw(data);
    },
    [sendDataRaw, stopMomentum, cancelTouchWheelQueue],
  );

  const pinchRef = useRef<{ startDist: number; startSize: number; changed: boolean } | null>(null);
  // Bumped when a font-changing pinch ends, so the resize commits once at gesture end.
  const [pinchGeneration, setPinchGeneration] = useState(0);
  const persistTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const touchScrollStartYRef = useRef<number | null>(null);
  const resetTouch = () => {
    touchForwardYRef.current = null;
    touchScrollStartYRef.current = null;
    touchStartRef.current = null;
  };
  const endPinch = () => {
    const changed = pinchRef.current?.changed;
    pinchRef.current = null;
    if (!changed) return;
    setPinchGeneration((g) => g + 1);
    if (persistTimerRef.current) clearTimeout(persistTimerRef.current);
    persistTimerRef.current = setTimeout(() => update({ [fontKey]: fontSize }), 400);
  };
  // Records forward-mode finger travel as queued wheel notches; returns false for a zero move.
  const trackForwardDrag = (touch: { clientX: number; clientY: number }) => {
    const dy = touch.clientY - touchForwardYRef.current!;
    const start = touchStartRef.current;
    if (start && Math.hypot(touch.clientX - start.x, touch.clientY - start.y) > TAP_SLOP_PX) {
      suppressTouchClickRef.current = true;
    }
    touchForwardYRef.current = touch.clientY;
    pushFlickSample(flickSamplesRef.current, { x: touch.clientX, y: touch.clientY, t: performance.now() });
    // Finger down reveals older content, a wheel up, hence the negation.
    enqueueTouchWheelDelta(-dy * FORWARD_TOUCH_GAIN, touch.clientX, touch.clientY);
  };

  const onTouchStart = (e: React.TouchEvent) => {
    touchActiveRef.current = true;
    stopMomentum();
    cancelTouchWheelQueue();
    flickSamplesRef.current = [];
    const [a, b] = [e.touches[0]!, e.touches[1]!];
    if (e.touches.length === 2) {
      pinchRef.current = {
        startDist: Math.hypot(a.clientX - b.clientX, a.clientY - b.clientY),
        startSize: fontSize,
        changed: false,
      };
      resetTouch();
      return;
    }
    if (e.touches.length !== 1) return;
    touchStartRef.current = { x: a.clientX, y: a.clientY, t: performance.now() };
    suppressTouchClickRef.current = false;
    if (forwardModeRef.current) {
      touchForwardYRef.current = a.clientY;
      wheelAccumRef.current = 0;
      flickSamplesRef.current = [{ x: a.clientX, y: a.clientY, t: performance.now() }];
    } else {
      // Detach now: iOS fires touchcancel when promoting the drag to a native scroll, finger still down.
      liveDetachedRef.current = true;
      touchScrollStartYRef.current = a.clientY;
    }
  };
  const onTouchMove = (e: React.TouchEvent) => {
    const t0 = e.touches[0]!;
    if (e.touches.length === 2 && pinchRef.current) {
      e.preventDefault();
      const dist = Math.hypot(t0.clientX - e.touches[1]!.clientX, t0.clientY - e.touches[1]!.clientY);
      const { startDist, startSize } = pinchRef.current;
      if (startDist > 0) {
        const next = Math.round(Math.max(MIN_FONT_SIZE, Math.min(MAX_FONT_SIZE, startSize * (dist / startDist))));
        if (next !== startSize) pinchRef.current.changed = true;
        setFontSize(next);
      }
    } else if (e.touches.length === 1 && forwardModeRef.current && touchForwardYRef.current != null) {
      // Page pan is blocked by touch-action on the scroller; React's touch listeners are passive.
      trackForwardDrag(t0);
    } else if (e.touches.length === 1 && !forwardModeRef.current && touchScrollStartYRef.current != null) {
      // A real scroll (past 8px) enters reading mode at once, so live appends stop sliding rows under the finger.
      if (Math.abs(t0.clientY - touchScrollStartYRef.current) > 8) {
        suppressTouchClickRef.current = true;
        enterReading(rowsRef.current);
      }
    }
  };
  const onTouchEnd = (e: React.TouchEvent) => {
    if (e.touches.length === 0) {
      const finalTouch = e.changedTouches[0];
      const start = touchStartRef.current;
      // A link keeps its native tap.
      const tap =
        finalTouch &&
        start &&
        forwardModeRef.current &&
        touchForwardYRef.current != null &&
        !suppressTouchClickRef.current &&
        Math.hypot(finalTouch.clientX - start.x, finalTouch.clientY - start.y) <= TAP_SLOP_PX &&
        performance.now() - start.t < TAP_MAX_MS &&
        !isLink(e.target)
          ? finalTouch
          : null;
      if (tap) {
        // Cancelling touchend stops the compatibility mouse events and click that would raise the keyboard.
        e.preventDefault();
        suppressTouchClickRef.current = true;
        forward.forwardTap(tap.clientX, tap.clientY);
      } else if (forwardModeRef.current && touchForwardYRef.current != null) {
        // A quick iOS swipe can coalesce every move into touchend.
        if (finalTouch && finalTouch.clientY !== touchForwardYRef.current) trackForwardDrag(finalTouch);
        const samples = flickSamplesRef.current;
        const first = samples[0];
        const last = samples[samples.length - 1];
        if (first && last && last.t > first.t && performance.now() - last.t <= FLICK_MAX_PAUSE_MS) {
          const raw = (last.y - first.y) / (last.t - first.t);
          const v = Math.max(-FLICK_MAX_VELOCITY, Math.min(FLICK_MAX_VELOCITY, raw));
          if (Math.abs(v) >= FLICK_MIN_VELOCITY) startMomentum(v, last.x, last.y);
        }
      }
      flickSamplesRef.current = [];
      touchActiveRef.current = false;
      resetTouch();
      // Ending at the bottom (a tap, or a scroll back down) re-attaches, undoing touchstart's detach.
      if (atBottom()) {
        liveDetachedRef.current = false;
        returnToLive(rowsRef.current * LIVE_WINDOW_SCREENS);
      }
    }
    if (e.touches.length < 2 && pinchRef.current) endPinch();
  };
  // touchcancel fires with the finger often still down (iOS native scroll promotion): stop tracking, never settle.
  const onTouchCancel = () => {
    touchActiveRef.current = false;
    resetTouch();
    flickSamplesRef.current = [];
    endPinch();
  };
  useEffect(
    () => () => {
      if (persistTimerRef.current) clearTimeout(persistTimerRef.current);
    },
    [],
  );

  // Grid sizing from the latched maximum height; the latch resets when the width changes.
  useEffect(() => {
    const el = scrollerRef.current;
    if (!el || !active) return;
    let timer: ReturnType<typeof setTimeout> | null = null;
    const compute = () => {
      const width = el.clientWidth;
      if (width <= 0 || el.clientHeight <= 0) return;
      const height = el.clientHeight + transientRowHeight;
      const cols = Math.floor(width / charW);
      const latch = latchRef.current;
      const widthChanged = Math.abs(width - latch.width) > 1;
      // Mid-pinch, or with the keyboard up before a latch exists, only the render width may change.
      if (pinchRef.current || (keyboardOpen && (widthChanged || latch.maxHeight === 0))) {
        if (cols >= 20) setRenderCols(cols);
        return;
      }
      if (widthChanged) {
        latch.width = width;
        latch.maxHeight = height;
      } else if (height > latch.maxHeight) {
        latch.maxHeight = height;
      }
      const rows = Math.floor(latch.maxHeight / lineH);
      // Implausibly small means a hidden or transitioning container.
      if (cols < 20 || rows < 5) return;
      rowsRef.current = rows;
      setRenderCols(cols);
      setPaneCols(cols);
      sendResize(cols, rows);
      if (!readingRef.current) setWindow(rows * LIVE_WINDOW_SCREENS);
    };
    const ro = new ResizeObserver(() => {
      pinIfWasAtBottom();
      if (timer) clearTimeout(timer);
      timer = setTimeout(compute, RESIZE_DEBOUNCE_MS);
    });
    ro.observe(el);
    return () => {
      ro.disconnect();
      if (timer) clearTimeout(timer);
    };
  }, [
    active,
    charW,
    lineH,
    latchRef,
    sendResize,
    setWindow,
    pinIfWasAtBottom,
    keyboardOpen,
    pinchGeneration,
    transientRowHeight,
  ]);

  // Opening the keyboard means typing: return to the live prompt before the viewport shrinks.
  useEffect(() => {
    if (!keyboardOpen && !focused) return;
    const id = requestAnimationFrame(() => {
      const el = scrollerRef.current;
      if (!el) return;
      forceLiveRef.current = true;
      liveDetachedRef.current = false;
      returnToLive(rowsRef.current * LIVE_WINDOW_SCREENS);
      el.scrollTop = liveScrollTarget(el);
      syncView();
    });
    return () => cancelAnimationFrame(id);
  }, [focused, keyboardOpen, forceLiveRef, liveDetachedRef, liveScrollTarget, returnToLive, syncView]);

  // Fast cadence only for the visible, active pane at the live edge.
  useEffect(() => {
    const sync = () => setCadence(active && document.visibilityState === "visible" && !reading);
    sync();
    document.addEventListener("visibilitychange", sync);
    return () => document.removeEventListener("visibilitychange", sync);
  }, [active, reading, setCadence]);

  // The geometry and wire stats the view is working from; see lib/liveDebug.ts.
  const liveDebug = useLiveDebug();
  const [frameTiming] = useState(() => new FrameTimingProbe());
  useLayoutEffect(() => {
    if (liveDebug && streamFrame) frameTiming.record(performance.now(), streamFrame.receivedAt);
  }, [liveDebug, streamFrame, frameTiming]);

  // Loaded lines wrap to more rows than the spacer rows they replace, and trimming the oldest scrollback removes
  // rows, so either would move a detached reader's text; restore the line they were reading.
  const anchorLayoutRef = useRef<{ spacer: number; layout: RowLayout; lineH: number; top: number } | null>(null);
  const onScrollerScroll = useCallback(() => {
    if (anchorLayoutRef.current && scrollerRef.current) anchorLayoutRef.current.top = scrollerRef.current.scrollTop;
    onScroll();
  }, [onScroll]);
  useLayoutEffect(() => {
    if (live.top != null) cursorAnchorRef.current = live.top;
    pinIfWasAtBottom();
    const el = scrollerRef.current;
    const prev = anchorLayoutRef.current;
    if (el && prev && liveDetachedRef.current && !forwardMode && prev.lineH === lineH) {
      // Shrunken content has already clamped scrollTop to the bottom; the last known position predates that.
      const clamped = el.scrollTop >= el.scrollHeight - el.clientHeight - 1;
      const from = clamped ? Math.max(el.scrollTop, prev.top) : el.scrollTop;
      const anchor = scrollAnchor(from, el.clientHeight, prev.spacer, prev.layout, lineH);
      const top = anchor && anchoredScrollTop(anchor, effectiveSpacerLines, visual, lineH);
      if (top != null && Math.abs(top - el.scrollTop) >= 1) el.scrollTop = top;
    }
    anchorLayoutRef.current = { spacer: effectiveSpacerLines, layout: visual, lineH, top: el?.scrollTop ?? 0 };
    // Match the virtualization window to the pinned position before paint.
    syncView();
    // `renderRowCount` changes the content height at the live edge, which must re-pin.
  }, [
    visual,
    effectiveSpacerLines,
    forwardMode,
    lineH,
    live,
    renderRowCount,
    cursorAnchorRef,
    liveDetachedRef,
    pinIfWasAtBottom,
    syncView,
  ]);

  // The Enter arrives through this view's input or App's keyboard proxy. The blur waits until after the key event,
  // since iOS can ignore one made while it still handles the Enter, and skips focus that has moved on meanwhile.
  const dismissSoftKeyboard = useCallback(() => {
    const owner = document.activeElement;
    if (!(owner instanceof HTMLElement)) return;
    if (owner !== inputRef.current && !owner.matches("[data-keyboard-proxy]")) return;
    setTimeout(() => {
      if (document.activeElement === owner) owner.blur();
    }, 0);
  }, [inputRef]);

  const input = useTerminalInput({
    active,
    inputRef,
    ctrlActiveRef,
    clearCtrl,
    sendData,
    sendPaste,
    uploadPastedImage,
    captureWriteAdmission,
    onTabEscape,
    // A hardware keyboard never occludes, so it keeps focus for the next line.
    onSubmit: chatStyle && coarse && keyboardOpen ? dismissSoftKeyboard : undefined,
    onProxyFocusChange,
  });

  const cursorRow = connected && !reading ? live.row : -1;
  // Trailing blanks are trimmed only at the normal-screen live edge: reading must keep scrollHeight stable, and
  // a full-screen app owns its whole grid.
  const visibleRowCount = reading || altScreen ? visual.rows.length : Math.min(renderRowCount, visual.rows.length);
  const { blocks, bottomPadLines } = mountedBlocks(visibleRowCount, effectiveSpacerLines, view, lineH);

  return (
    <div
      className="absolute inset-0"
      data-live-terminal
      onDragOver={(e) => input.onDragOver(e.nativeEvent)}
      onDrop={(e) => {
        // Like click-to-type, a touch device keeps its keyboard closed.
        if (input.onDrop(e.nativeEvent) && !coarse) inputRef.current?.focus();
      }}
    >
      <div
        ref={scrollerRef}
        onScroll={onScrollerScroll}
        onWheel={forward.onWheel}
        onClick={focusInputOnTap}
        // A tap on a link moves no focus, so the keyboard stays open or closed as it was.
        onMouseDown={(e) => {
          if (coarse && isLink(e.target)) e.preventDefault();
        }}
        onPointerDown={(e) => shiftSelect.onPointerDown(e) || forward.onPointerDown(e)}
        onPointerMove={(e) => shiftSelect.onPointerMove(e) || forward.onPointerMove(e)}
        onPointerUp={(e) => shiftSelect.onPointerUp(e) || forward.endPointerForward(e)}
        onPointerCancel={(e) => shiftSelect.onPointerCancel(e) || forward.endPointerForward(e)}
        onContextMenu={(e) => {
          if (forwardModeRef.current) e.preventDefault();
        }}
        onTouchStart={onTouchStart}
        onTouchMove={onTouchMove}
        onTouchEnd={onTouchEnd}
        onTouchCancel={onTouchCancel}
        // Insets, not padding: padding would inflate clientWidth/clientHeight and over-count the grid sent to tmux.
        // The desktop side inset keeps column 0 clear of the parent's 1px pane frame; touch draws no frame.
        className={`absolute ${coarse ? "inset-x-[2px]" : showScrollbar ? "left-[6px]" : "inset-x-[6px]"} top-0 bottom-[8px] font-mono flex flex-col ${
          forwardMode ? "overflow-hidden" : "overflow-y-auto overflow-x-clip"
        }`}
        style={
          {
            right: showScrollbar ? 6 + FORWARD_SCROLLBAR_WIDTH_PX + 2 : undefined,
            fontSize: `${fontSize}px`,
            fontFamily,
            lineHeight: `${lineH}px`,
            // A variable, so a re-measure restyles mounted rows without re-rendering them.
            "--term-cell": `${charW}px`,
            background: "var(--term-bg, #1f1f1f)",
            color: "var(--term-fg, #e5e5e5)",
            // A fixed grid: ligatures would merge cells.
            fontVariantLigatures: "none",
            fontFeatureSettings: '"liga" 0, "calt" 0',
            overscrollBehavior: "contain",
            // Declarative, because React's touch listeners are passive and cannot stop the page pan.
            touchAction: forwardGestures ? "none" : undefined,
            // No -webkit-overflow-scrolling: Safari rasterizes that layer at 1x. Browser scroll anchoring is off
            // because the layout effect re-anchors the reader by pane line.
            overflowAnchor: "none",
          } as CSSProperties
        }
      >
        <span
          ref={measureRef}
          aria-hidden="true"
          className="absolute whitespace-pre"
          style={{ visibility: "hidden", pointerEvents: "none" }}
        >
          MMMMMMMMMMMMMMMMMMMM
        </span>
        {/* `mt-auto` bottom-aligns a short screen; it collapses once content overflows. */}
        <div className={`relative whitespace-pre ${chatStyle ? "mt-auto" : ""}`} data-live-content>
          {blocks.flatMap(({ padLines, start, end }, block) => [
            padLines > 0 ? (
              <div key={`pad-${block}`} style={{ height: `${padLines * lineH}px` }} aria-hidden="true" />
            ) : null,
            // Keyed by pane line (invariant as the agent appends) and wrap offset. Pads sit in the same flat
            // list because a wrapper keyed on the range would remount rows and drop the selection.
            ...visual.rows.slice(start, end).map((segs, j) => {
              const i = start + j;
              const src = visual.source[i]!;
              return (
                <Row
                  key={`${effectiveSpacerLines + src.line}:${src.wrap}`}
                  segs={segs}
                  cursorCol={i === cursorRow ? live.col : null}
                  focused={i === cursorRow && focused}
                />
              );
            }),
          ])}
          {bottomPadLines > 0 && <div style={{ height: `${bottomPadLines * lineH}px` }} aria-hidden="true" />}
        </div>
      </div>

      {showScrollbar && (
        <ForwardScrollbar
          // A hidden terminal stays mounted, so going inactive must end a hold in progress too.
          disabled={selectionHeld || !active}
          pageNotches={pageNotches}
          scrollNotches={forward.scrollNotches}
          cancelScroll={cancelTouchWheelQueue}
        />
      )}

      {liveDebug && (
        <div
          aria-hidden="true"
          className="absolute top-1 left-1 z-20 font-mono text-[10px] md:text-meta leading-tight text-amber-300 bg-black/80 rounded px-1.5 py-1 pointer-events-none whitespace-pre"
          data-live-debug
        >
          {[
            `rows=${frame?.rows ?? "-"} hist=${frame?.history ?? "-"} lines=${lines.length}`,
            `grid=${renderCols}cols spacer=${spacerLines} lastNonBlank=${lastNonBlankRow}`,
            `cur=${frame?.cursor ? `${frame.cursor.x},${frame.cursor.y}` : "null"} -> row=${live.row} col=${live.col}`,
            `lineH=${lineH.toFixed(2)} charW=${charW.toFixed(3)}`,
            `seq=${frame?.seq ?? "-"} alt=${altScreen ? 1 : 0} fps=${frameTiming.fps().toFixed(1)} paint=${frameTiming
              .meanPaintMs()
              .toFixed(1)}ms`,
            `transport=${transport ?? "-"} frames=${liveStats?.frames ?? "-"} patches=${
              liveStats?.patches ?? "-"
            } resyncs=${liveStats?.resyncs ?? "-"} wire=${
              liveStats ? `${(liveStats.wireBytes / 1024).toFixed(1)}k` : "-"
            }`,
            viewportDebugLine(),
          ].join("\n")}
        </div>
      )}
      {liveDebug && <InputTraceOverlay inputRef={inputRef} active={active} />}

      {(reading || selectionHeld) && (
        <button
          type="button"
          onClick={jumpToLatest}
          aria-label="Back to live"
          className={`absolute ${coarse ? "right-3 bottom-3" : "right-3 bottom-16"} z-10 w-10 h-10 rounded-full bg-surface-800/90 border border-surface-700/30 text-text-secondary flex items-center justify-center shadow-lg backdrop-blur-sm active:scale-95 motion-safe:animate-[fadeIn_200ms_ease-out]`}
        >
          <StrokeIcon size={16} strokeWidth="2" hidden>
            <polyline points="6 9 12 15 18 9" />
          </StrokeIcon>
        </button>
      )}

      <textarea
        ref={inputRef}
        aria-label="Live terminal input"
        aria-describedby={inputDescription ? inputDescriptionId : undefined}
        readOnly={readOnly}
        className="absolute bottom-2 left-2 w-px h-px opacity-0"
        // iOS draws the caret ignoring opacity; caret-color hides it.
        style={{ fontSize: "16px", caretColor: "transparent", color: "transparent" }}
        onFocus={() => {
          setFocused(true);
          onInputFocusChange(true);
        }}
        onBlur={() => {
          setFocused(false);
          onInputFocusChange(false);
        }}
        autoCapitalize="off"
        autoCorrect="off"
        autoComplete="off"
        spellCheck={false}
        onKeyDownCapture={(e) => input.onKeyDownCapture(e.nativeEvent)}
        onKeyDown={(e) => input.onKeyDown(e.nativeEvent)}
        onPaste={(e) => input.onPaste(e.nativeEvent)}
        // The textarea holds focus but never a selection, so a native copy takes the rendered one.
        onCopy={(e) => {
          const ta = e.currentTarget;
          const selection = document.getSelection();
          const scroller = scrollerRef.current;
          // Only a selection wholly inside the terminal; one reaching into the page keeps the browser's copy.
          const inside = (node: Node | null | undefined) => !!node && !!scroller?.contains(node);
          if (ta.selectionStart !== ta.selectionEnd || !inside(selection?.anchorNode) || !inside(selection?.focusNode))
            return;
          const text = selectedTerminalText(selection);
          if (!text.trim()) return;
          e.preventDefault();
          e.clipboardData.setData("text/plain", text);
        }}
        onCompositionStart={() => input.onCompositionStart()}
        onCompositionEnd={() => input.onCompositionEnd()}
      />
      {inputDescription && (
        <span id={inputDescriptionId} hidden>
          {inputDescription}
        </span>
      )}
    </div>
  );
}
