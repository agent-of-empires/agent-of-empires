import { useCallback, useRef } from "react";
import type { RefObject } from "react";

/** The selected terminal text without the trailing blanks that pad each row to the grid. */
export function selectedTerminalText(selection: Selection | null): string {
  return (selection?.toString() ?? "")
    .split("\n")
    .map((line) => line.trimEnd())
    .join("\n");
}

/**
 * Copies `text` over the selection it came from, during the press's activation. Unlike the shared fallback, neither
 * path selects a scratch element, so the selection and the input's focus stay as they are.
 */
function copySelected(text: string) {
  const viaEvent = () => {
    const put = (e: ClipboardEvent) => {
      e.stopImmediatePropagation();
      e.preventDefault();
      e.clipboardData?.setData("text/plain", text);
    };
    document.addEventListener("copy", put, true);
    try {
      document.execCommand("copy");
    } finally {
      document.removeEventListener("copy", put, true);
    }
  };
  if (window.isSecureContext && navigator.clipboard?.writeText) navigator.clipboard.writeText(text).catch(viaEvent);
  else viaEvent();
}

function caretAt(x: number, y: number): { node: Node; offset: number } | null {
  if (document.caretPositionFromPoint) {
    const p = document.caretPositionFromPoint(x, y);
    return p ? { node: p.offsetNode, offset: p.offset } : null;
  }
  const r = document.caretRangeFromPoint?.(x, y);
  return r ? { node: r.startContainer, offset: r.startOffset } : null;
}

/**
 * Shift+drag selects rendered text from the press point and copies it on release, in both the normal screen and a
 * mouse app's. The browser's own Shift+press would extend whatever selection already exists instead.
 */
export function useShiftSelection(scrollerRef: RefObject<HTMLElement | null>) {
  // The mouse pointer that started the selection; another pointer can't move or end it.
  const pointerRef = useRef<number | null>(null);
  // Where the press put the selection's anchor. A repaint of the pressed row while the selection is still collapsed
  // moves the anchor to the row's start, since the hold skips a collapsed selection; rows that merely shift keep it.
  const pressRef = useRef<{ x: number; y: number; node: Node; offset: number } | null>(null);
  const caretInContent = useCallback(
    (x: number, y: number) => {
      const content = scrollerRef.current?.querySelector("[data-live-content]");
      const caret = caretAt(x, y);
      return caret && content?.contains(caret.node) ? caret : null;
    },
    [scrollerRef],
  );

  /** True when the press starts a Shift selection, so the caller skips its own handling. */
  const onPointerDown = useCallback(
    (e: React.PointerEvent) => {
      if (e.pointerType !== "mouse" || e.button !== 0 || !e.shiftKey || e.ctrlKey || e.metaKey || e.altKey) {
        return false;
      }
      const caret = caretInContent(e.clientX, e.clientY);
      const selection = document.getSelection();
      if (!caret || !selection) return false;
      e.preventDefault();
      selection.collapse(caret.node, caret.offset);
      pointerRef.current = e.pointerId;
      pressRef.current = { x: e.clientX, y: e.clientY, node: caret.node, offset: caret.offset };
      try {
        (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
      } catch {
        // Unsupported in jsdom; capture is optional.
      }
      return true;
    },
    [caretInContent],
  );

  const onPointerMove = useCallback(
    (e: React.PointerEvent) => {
      if (pointerRef.current === null) return false;
      if (e.pointerId !== pointerRef.current) return true;
      e.preventDefault();
      const caret = caretInContent(e.clientX, e.clientY);
      const selection = document.getSelection();
      if (!caret || !selection) return true;
      const press = pressRef.current;
      const moved = press && (selection.anchorNode !== press.node || selection.anchorOffset !== press.offset);
      const start = moved ? caretInContent(press.x, press.y) : null;
      if (press && start) {
        selection.setBaseAndExtent(start.node, start.offset, caret.node, caret.offset);
        pressRef.current = { ...press, node: start.node, offset: start.offset };
      } else selection.extend(caret.node, caret.offset);
      return true;
    },
    [caretInContent],
  );

  const onPointerUp = useCallback((e: React.PointerEvent) => {
    if (pointerRef.current === null) return false;
    if (e.pointerId !== pointerRef.current) return true;
    pointerRef.current = null;
    pressRef.current = null;
    try {
      (e.currentTarget as HTMLElement).releasePointerCapture(e.pointerId);
    } catch {
      // Capture may never have been taken.
    }
    const text = selectedTerminalText(document.getSelection());
    if (text.trim()) copySelected(text);
    return true;
  }, []);

  return { onPointerDown, onPointerMove, onPointerUp };
}
