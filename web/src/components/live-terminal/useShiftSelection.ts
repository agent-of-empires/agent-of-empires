import { useCallback, useRef } from "react";
import type { RefObject } from "react";
import { writeClipboard } from "../../lib/clipboard";

/** The selected terminal text without the trailing blanks that pad each row to the grid. */
export function selectedTerminalText(selection: Selection | null): string {
  return (selection?.toString() ?? "")
    .split("\n")
    .map((line) => line.trimEnd())
    .join("\n");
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
  const selectingRef = useRef(false);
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
      selectingRef.current = true;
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
      if (!selectingRef.current) return false;
      e.preventDefault();
      const caret = caretInContent(e.clientX, e.clientY);
      if (caret) document.getSelection()?.extend(caret.node, caret.offset);
      return true;
    },
    [caretInContent],
  );

  const onPointerUp = useCallback((e: React.PointerEvent) => {
    if (!selectingRef.current) return false;
    selectingRef.current = false;
    try {
      (e.currentTarget as HTMLElement).releasePointerCapture(e.pointerId);
    } catch {
      // Capture may never have been taken.
    }
    const selection = document.getSelection();
    const text = selectedTerminalText(selection);
    if (!text.trim() || !selection || selection.rangeCount === 0) return true;
    // The press's activation still covers this write. The plain-HTTP fallback selects a scratch textarea, so put
    // the selection back afterwards.
    const range = selection.getRangeAt(0).cloneRange();
    void writeClipboard(text).then(() => {
      const now = document.getSelection();
      if (now && (now.isCollapsed || now.rangeCount === 0)) {
        now.removeAllRanges();
        now.addRange(range);
      }
    });
    return true;
  }, []);

  return { onPointerDown, onPointerMove, onPointerUp };
}
