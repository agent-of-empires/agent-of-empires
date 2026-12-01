import { useId, useRef, useState } from "react";
import { X } from "lucide-react";
import { useIsWideViewport } from "../hooks/useIsWideViewport";
import { MENU, MENU_PHONE } from "../lib/surfaces";
import { useOutsideDismiss } from "./useOutsideDismiss";

const TEXT = "Live updates are delayed";
const DOT = "size-[7px] shrink-0 rounded-full bg-status-waiting";
const RECONNECT =
  "h-6 shrink-0 rounded px-2.5 bg-surface-700 text-text-primary hover:bg-surface-600 cursor-pointer whitespace-nowrap";
const DISMISS =
  "size-6 shrink-0 inline-flex items-center justify-center rounded text-text-secondary hover:bg-surface-700/60 hover:text-text-primary cursor-pointer";

export interface LiveUpdatesStatusProps {
  onReconnect: () => void;
  onDismiss: () => void;
}

/** The header's notice that the status stream is down while the API still answers. */
export function LiveUpdatesStatus({ onReconnect, onDismiss }: LiveUpdatesStatusProps) {
  const wide = useIsWideViewport();
  if (wide) {
    return (
      <div
        role="status"
        data-testid="live-updates-status"
        className="flex h-8 shrink-0 items-center gap-2 rounded-md border border-surface-700 bg-surface-800 pl-3 pr-1 text-[12px] text-text-primary"
      >
        <span aria-hidden="true" className={DOT} />
        <span className="whitespace-nowrap">{TEXT}</span>
        <button type="button" onClick={onReconnect} className={RECONNECT}>
          Reconnect
        </button>
        <button type="button" onClick={onDismiss} aria-label="Dismiss" className={DISMISS}>
          <X className="size-3" aria-hidden />
        </button>
      </div>
    );
  }
  return <PhoneStatus onReconnect={onReconnect} onDismiss={onDismiss} />;
}

/** A phone keeps the header's controls in view: a dot that opens the notice. */
function PhoneStatus({ onReconnect, onDismiss }: LiveUpdatesStatusProps) {
  const [open, setOpen] = useState(false);
  const buttonRef = useRef<HTMLButtonElement>(null);
  const popoverRef = useRef<HTMLDivElement>(null);
  const popoverId = useId();
  useOutsideDismiss(open, [buttonRef, popoverRef], (e) => {
    setOpen(false);
    if (e.type === "keydown") buttonRef.current?.focus();
  });
  const act = (fn: () => void) => () => {
    setOpen(false);
    fn();
  };
  return (
    <div role="status" data-testid="live-updates-status" className="relative shrink-0">
      <button
        ref={buttonRef}
        type="button"
        onClick={() => setOpen((o) => !o)}
        aria-label={TEXT}
        aria-expanded={open}
        aria-controls={open ? popoverId : undefined}
        className="size-8 inline-flex items-center justify-center rounded-md float-control cursor-pointer"
      >
        <span aria-hidden="true" className={DOT} />
      </button>
      {open && (
        <div
          ref={popoverRef}
          id={popoverId}
          role="dialog"
          aria-label={TEXT}
          className={`${MENU} ${MENU_PHONE} absolute right-0 top-full mt-1 z-50 flex w-max items-center gap-2 px-3 text-[13px] text-text-primary`}
        >
          <span className="whitespace-nowrap">{TEXT}</span>
          <button type="button" onClick={act(onReconnect)} className={RECONNECT}>
            Reconnect
          </button>
          <button type="button" onClick={act(onDismiss)} aria-label="Dismiss" className={DISMISS}>
            <X className="size-3" aria-hidden />
          </button>
        </div>
      )}
    </div>
  );
}
