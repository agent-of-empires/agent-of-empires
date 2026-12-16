import { type Ref, useCallback, useId, useLayoutEffect, useRef, useState } from "react";
import { X } from "lucide-react";
import { useIsWideViewport } from "../hooks/useIsWideViewport";
import { useMediaQuery } from "../hooks/useMediaQuery";
import { BUTTON_INLINE, MENU, MENU_PHONE } from "../lib/surfaces";
import { useOutsideDismiss } from "./useOutsideDismiss";

const TEXT = "Live updates are delayed";
const DOT = "size-[7px] shrink-0 rounded-full bg-status-waiting";
const DISMISS =
  "size-8 max-md:size-11 shrink-0 inline-flex items-center justify-center rounded-lg text-text-secondary hover:bg-surface-700/60 hover:text-text-primary cursor-pointer";

export interface LiveUpdatesStatusProps {
  onReconnect: () => void;
  onDismiss: () => void;
}

/** The notice goes when dismissed or reconnected; focus inside it moves to the next visible header control, not
 *  the body. Between its wide and compact forms, focus moves to the new one's first button. */
function useFocusHandOff() {
  // The root mounted last: crossing the breakpoint swaps it, and a cleared ref must not erase it before cleanup.
  const lastRoot = useRef<HTMLDivElement | null>(null);
  const hadFocus = useRef(false);
  const rootRef = useCallback((el: HTMLDivElement) => {
    lastRoot.current = el;
    if (hadFocus.current) el.querySelector("button")?.focus();
    return () => {
      hadFocus.current = el.contains(document.activeElement);
    };
  }, []);
  useLayoutEffect(
    () => () => {
      const root = lastRoot.current;
      if (!root?.contains(document.activeElement)) return;
      const scope = root.closest("header") ?? document.body;
      // A phone renders desktop-only controls hidden; focus() on one would drop focus to the body.
      const others = [...scope.querySelectorAll<HTMLElement>("button:not([disabled]), a[href]")].filter(
        (el) => !root.contains(el) && el.getClientRects().length > 0,
      );
      const next = others.find((el) => root.compareDocumentPosition(el) & Node.DOCUMENT_POSITION_FOLLOWING);
      (next ?? others.at(-1))?.focus();
    },
    [],
  );
  return rootRef;
}

/** The header's notice that the status stream is down while the API still answers. `fullPage` is a header with Back
 *  and a title, which has room for the whole notice only from 1024px. */
export function LiveUpdatesStatus({
  onReconnect,
  onDismiss,
  fullPage = false,
}: LiveUpdatesStatusProps & { fullPage?: boolean }) {
  const desktop = useIsWideViewport();
  const roomy = useMediaQuery("(min-width: 1024px)", true);
  const wide = fullPage ? roomy : desktop;
  const rootRef = useFocusHandOff();
  if (wide) {
    return (
      <div
        ref={rootRef}
        role="status"
        data-testid="live-updates-status"
        className="flex shrink-0 items-center gap-1.5 rounded-md border border-surface-700 bg-surface-800 pl-3 pr-px text-[12px] md:text-meta text-text-primary"
      >
        <span aria-hidden="true" className={DOT} />
        <span className="whitespace-nowrap">{TEXT}</span>
        <button type="button" onClick={onReconnect} className={BUTTON_INLINE}>
          Reconnect
        </button>
        <button type="button" onClick={onDismiss} aria-label="Dismiss" className={DISMISS}>
          <X className="size-3" aria-hidden />
        </button>
      </div>
    );
  }
  return <CompactStatus rootRef={rootRef} onReconnect={onReconnect} onDismiss={onDismiss} />;
}

/** Keeps a narrow header's controls in view: a dot that opens the notice. */
function CompactStatus({ rootRef, onReconnect, onDismiss }: LiveUpdatesStatusProps & { rootRef: Ref<HTMLDivElement> }) {
  const [open, setOpen] = useState(false);
  const buttonRef = useRef<HTMLButtonElement>(null);
  const popoverRef = useRef<HTMLDivElement>(null);
  const popoverId = useId();
  useOutsideDismiss(open, [buttonRef, popoverRef], (e) => {
    setOpen(false);
    if (e.type === "keydown") buttonRef.current?.focus();
  });
  // The dot stays when the popover closes, so focus returns to it.
  const act = (fn: () => void) => () => {
    setOpen(false);
    buttonRef.current?.focus();
    fn();
  };
  return (
    <div ref={rootRef} role="status" data-testid="live-updates-status" className="relative shrink-0">
      <button
        ref={buttonRef}
        type="button"
        // The app's capture-phase Escape would otherwise also close what is under the popover.
        data-owns-escape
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
          data-owns-escape="open"
          // The floating phone header passes taps through everything but its buttons and menus; this is neither.
          className={`${MENU} ${MENU_PHONE} pointer-events-auto absolute right-0 top-full mt-1 z-50 flex w-max max-w-[calc(100vw-4rem)] flex-wrap items-center justify-end gap-2 px-3 text-[13px] md:text-body text-text-primary`}
        >
          <span className="whitespace-nowrap">{TEXT}</span>
          <button type="button" onClick={act(onReconnect)} className={BUTTON_INLINE}>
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
