import { useRef, useState } from "react";
import { flushSync } from "react-dom";

/** A locked form drops the keyboard focus; this puts it back once the form is open again. */
export function useBusy() {
  const [busy, setBusy] = useState(false);
  const focused = useRef<HTMLElement | null>(null);
  const change = (next: boolean) => {
    if (next) focused.current = document.activeElement as HTMLElement | null;
    flushSync(() => setBusy(next));
    if (!next && document.activeElement === document.body) focused.current?.focus();
  };
  return [busy, change] as const;
}
