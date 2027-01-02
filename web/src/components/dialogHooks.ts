import { useCallback, useEffect, useLayoutEffect, useRef, useState, type RefObject } from "react";
import { keepHeldKey } from "../lib/heldKey";

/** Focuses `target` on mount; on unmount returns focus to `returnTo`, else the previously focused element. */
export function useDialogFocus(
  target: RefObject<HTMLElement | null>,
  select = false,
  returnTo?: RefObject<HTMLElement | null>,
) {
  const previous = useRef<HTMLElement | null>(null);
  useEffect(() => {
    previous.current = document.activeElement as HTMLElement | null;
    target.current?.focus();
    if (select) (target.current as HTMLInputElement | null)?.select();
    // The row is re-read at unmount on purpose: it may have remounted since open.
    // eslint-disable-next-line react-hooks/exhaustive-deps
    return () => (returnTo?.current ?? previous.current)?.focus?.();
    // Mount-only: focus moves once when the dialog opens.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
}

/** Runs `action` with a busy flag that stays set on success (the dialog unmounts) and clears on failure. */
export function useBusyAction(action: () => Promise<void>) {
  const [busy, setBusy] = useState(false);
  const run = useCallback(async () => {
    setBusy(true);
    try {
      await action();
    } catch {
      setBusy(false);
    }
  }, [action]);
  return [busy, run] as const;
}

/** How long an offer that opens by itself ignores answers. */
export const ANSWER_DELAY_MS = 600;
/** Longer than the gap between the repeats of a held key. */
const REPEAT_GAP_MS = 150;

/**
 * Whether a dialog that opened by itself may take an answer yet. A second Enter or tap meant for the form
 * before it, or a key still held down, decides nothing.
 */
export function useAnswerDelay(): () => boolean {
  const readyAt = useRef(Infinity);
  useLayoutEffect(() => {
    readyAt.current = performance.now() + ANSWER_DELAY_MS;
  }, []);
  return useCallback(() => {
    const now = performance.now();
    if (now >= readyAt.current) return true;
    readyAt.current = Math.max(readyAt.current, now + REPEAT_GAP_MS);
    return false;
  }, []);
}

const OWNS_ENTER = ["INPUT", "TEXTAREA", "BUTTON", "SELECT"];

/**
 * Escape cancels; Enter confirms unless a focused control already handles Enter. Repeats of a held Enter press
 * nothing, so the press that opened the dialog can't also answer it, nor the one that closed it press what is behind.
 */
export function useConfirmKeys(onCancel: () => void, onConfirm: () => void, busy = false) {
  useLayoutEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") return onCancel();
      if (e.key !== "Enter") return;
      const { tagName } = e.target as HTMLElement;
      if (e.repeat && (tagName === "BUTTON" || !OWNS_ENTER.includes(tagName))) return e.preventDefault();
      if (busy || OWNS_ENTER.includes(tagName)) return;
      e.preventDefault();
      onConfirm();
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, [onCancel, onConfirm, busy]);
  useLayoutEffect(() => () => keepHeldKey("Enter"), []);
}
