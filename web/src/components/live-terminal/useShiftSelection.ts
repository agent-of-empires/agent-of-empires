import { useCallback, useEffect, useRef, useState } from "react";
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
 * mouse app's. The browser's own Shift+press would extend whatever selection already exists instead. `pressing` is
 * true from the press until the release, a cancel, a release outside the terminal or the window losing focus; the
 * caller holds the frame meanwhile, so output never moves the pressed text.
 */
export function useShiftSelection(scrollerRef: RefObject<HTMLElement | null>) {
  // The mouse pointer that started the selection; another pointer can't move or end it.
  const pointerRef = useRef<number | null>(null);
  const [pressing, setPressing] = useState(false);
  const caretInContent = useCallback(
    (x: number, y: number) => {
      const content = scrollerRef.current?.querySelector("[data-live-content]");
      const caret = caretAt(x, y);
      return caret && content?.contains(caret.node) ? caret : null;
    },
    [scrollerRef],
  );

  const end = useCallback((copy: boolean) => {
    if (pointerRef.current === null) return false;
    pointerRef.current = null;
    setPressing(false);
    const text = selectedTerminalText(document.getSelection());
    if (copy && text.trim()) copySelected(text);
    return true;
  }, []);

  // A release the terminal never sees (capture refused, or the pointer left the window) still ends the press.
  useEffect(() => {
    if (!pressing) return;
    const released = () => end(true);
    const blurred = () => end(false);
    document.addEventListener("mouseup", released);
    window.addEventListener("blur", blurred);
    return () => {
      document.removeEventListener("mouseup", released);
      window.removeEventListener("blur", blurred);
    };
  }, [pressing, end]);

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
      setPressing(true);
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
      if (caret && selection) selection.extend(caret.node, caret.offset);
      return true;
    },
    [caretInContent],
  );

  const release = useCallback(
    (e: React.PointerEvent, copy: boolean) => {
      if (pointerRef.current === null) return false;
      if (e.pointerId !== pointerRef.current) return true;
      try {
        (e.currentTarget as HTMLElement).releasePointerCapture(e.pointerId);
      } catch {
        // Capture may never have been taken.
      }
      return end(copy);
    },
    [end],
  );
  const onPointerUp = useCallback((e: React.PointerEvent) => release(e, true), [release]);
  const onPointerCancel = useCallback((e: React.PointerEvent) => release(e, false), [release]);

  return { onPointerDown, onPointerMove, onPointerUp, onPointerCancel, pressing };
}
