import { useEffect, useLayoutEffect, useRef, useState, type FocusEvent, type MouseEventHandler } from "react";
import { createPortal } from "react-dom";
import { ChevronDown, ChevronUp, CircleAlert, X } from "lucide-react";
import { useConnectionBanner } from "../hooks/useConnectionBanner";
import { useFocusTrap } from "../hooks/useFocusTrap";
import { canTakeFocusBack } from "../lib/editingFocus";
import { clearErrors, dismissError, setErrorsOpen, shrinkErrors, useErrorLog, type AppError } from "../lib/errorLog";
import { BUTTON_GHOST_SM, BUTTON_INLINE, MENU, ROWS } from "../lib/surfaces";

const LINE_MS = 10_000;

/** What is left of the newest error's time. Kept outside the line, which a dialog remounts. */
let remaining: { error: AppError | null; ms: number } = { error: null, ms: 0 };

// The fixed line over a dialog: opaque, at the page's top edge, where it covers the least of the dialog.
const LIFTED =
  "fixed inset-x-0 top-[calc(var(--vv-offset-top,0px)+env(safe-area-inset-top))] z-[95] bg-surface-850 shadow-xl max-md:inset-x-3 max-md:mt-2 max-md:overflow-hidden max-md:rounded-xl max-md:border max-md:border-surface-700/60";

/** The element that shows an error's message, which tells the buttons of one error from another's. */
const messageId = (error: AppError) => `error-message-${error.id}`;

const countLabel = (n: number) => `${n} ${n === 1 ? "error" : "errors"}`;

/** What opens the list: the line, else the number on screen, since a phone's own page header hides the app's. */
function errorAnchor(): HTMLElement | undefined {
  const anchors = Array.from(document.querySelectorAll<HTMLElement>("[data-error-anchor]"));
  return (
    anchors.find((el) => el.closest("[data-testid=error-line]")) ?? anchors.find((el) => el.checkVisibility?.() ?? true)
  );
}

/** Where focus was before it entered the line, the list or the number. */
let focusBefore: Element | null = null;
function noteFocusBefore(e: FocusEvent) {
  if (!e.relatedTarget?.closest("[data-error-ui]")) focusBefore = e.relatedTarget;
}

/** On a part that can go away while it holds focus: hands focus to the part that replaces it, else back. */
function useFocusHandoff<T extends HTMLElement>() {
  const ref = useRef<T>(null);
  useLayoutEffect(() => {
    const el = ref.current;
    return () => {
      if (!el?.contains(document.activeElement)) return;
      queueMicrotask(() => {
        if (document.activeElement !== document.body) return;
        const next = errorAnchor();
        if (next) {
          const before = focusBefore;
          next.focus();
          focusBefore = before;
        } else if (canTakeFocusBack(focusBefore)) focusBefore.focus({ preventScroll: true });
      });
    };
  }, []);
  return ref;
}

const DIM = ".page-dim, .page-dim-image";
const touchesDim = (node: Node) => node instanceof Element && (node.matches(DIM) || !!node.querySelector(DIM));

/** Whether a dialog or sheet dims the page, and the banners' slot with it. */
function useDimmed(): boolean {
  const [dimmed, setDimmed] = useState(false);
  useLayoutEffect(() => {
    const read = () =>
      setDimmed(Array.from(document.querySelectorAll(DIM)).some((el) => !el.closest(".invisible, [hidden]")));
    read();
    // A running Session changes the page all the time, so only a change that holds a dim reads it again.
    const observer = new MutationObserver((records) => {
      const changed = records.flatMap((r) =>
        r.type === "attributes" ? r.target : [...r.addedNodes, ...r.removedNodes],
      );
      if (changed.some(touchesDim)) read();
    });
    observer.observe(document.body, {
      subtree: true,
      childList: true,
      attributes: true,
      attributeFilter: ["class", "hidden"],
    });
    return () => observer.disconnect();
  }, []);
  return dimmed;
}

function CloseButton({ error, onClick }: { error: AppError; onClick: MouseEventHandler<HTMLButtonElement> }) {
  return (
    <button
      type="button"
      data-error-close
      aria-label="Dismiss error"
      aria-describedby={messageId(error)}
      onClick={onClick}
      className="flex h-8 w-8 max-md:h-11 max-md:w-11 shrink-0 cursor-pointer items-center justify-center rounded-lg text-text-secondary hover:bg-surface-700/50 hover:text-text-primary focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500"
    >
      <X className="size-4" aria-hidden />
    </button>
  );
}

function ActionButton({ error }: { error: AppError }) {
  const { id, action } = error;
  const { sessionId } = useErrorLog();
  if (!action || (action.sessionId && action.sessionId === sessionId)) return null;
  return (
    <button
      type="button"
      aria-describedby={messageId(error)}
      className={BUTTON_INLINE}
      onClick={() => {
        if (action.run() === false) return;
        dismissError(id);
        shrinkErrors();
      }}
    >
      {action.label}
    </button>
  );
}

/** The newest error, in the banners' slot. `covered` says something other than a dialog hides that slot. */
export function ErrorLine({ covered }: { covered: boolean }) {
  const lifted = useDimmed() || covered;
  return lifted ? createPortal(<Line lifted />, document.body) : <Line />;
}

function Line({ lifted = false }: { lifted?: boolean }) {
  const { errors, open } = useErrorLog();
  const newest = errors[0]!;
  const ref = useFocusHandoff<HTMLDivElement>();
  const [hover, setHover] = useState(false);
  const [focus, setFocus] = useState(false);
  const held = hover || focus || open;
  // Runs only while this is on screen, so an error from behind a connection bar or a hidden tab gets its full time.
  useEffect(() => {
    if (remaining.error !== newest) remaining = { error: newest, ms: LINE_MS };
    if (held) return;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let since = 0;
    const pause = () => {
      if (timer === undefined) return;
      clearTimeout(timer);
      timer = undefined;
      remaining.ms -= performance.now() - since;
    };
    const resume = () => {
      pause();
      if (document.hidden) return;
      since = performance.now();
      timer = setTimeout(shrinkErrors, remaining.ms);
    };
    resume();
    document.addEventListener("visibilitychange", resume);
    return () => {
      pause();
      document.removeEventListener("visibilitychange", resume);
    };
  }, [held, newest]);

  const toggle = () => setErrorsOpen(!open);
  const Chevron = open ? ChevronUp : ChevronDown;
  return (
    <div
      ref={ref}
      data-error-ui
      data-testid="error-line"
      className={lifted ? LIFTED : undefined}
      onPointerEnter={() => setHover(true)}
      onPointerLeave={() => setHover(false)}
      onFocus={(e) => {
        noteFocusBefore(e);
        // A mouse click leaves focus behind, and that must not keep the line up.
        setFocus(e.target.matches(":focus-visible"));
      }}
      onBlur={(e) => !e.currentTarget.contains(e.relatedTarget) && setFocus(false)}
    >
      <div className="flex min-h-10 items-center gap-2 border-b border-status-error/30 bg-status-error/10 py-1 pl-4 pr-2 max-md:border-b-0 max-md:gap-1 max-md:py-0 max-md:pl-3 max-md:pr-0 text-[13px] md:text-body animate-fade-in">
        <CircleAlert className="size-4 shrink-0 text-status-error" aria-hidden />
        {/* A cut message opens the list, which shows it whole. */}
        <button
          type="button"
          id={open ? undefined : messageId(newest)}
          data-error-anchor
          aria-expanded={open}
          onClick={toggle}
          className="min-w-0 flex-1 cursor-pointer truncate rounded-sm text-left text-text-primary max-md:min-h-11 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500"
        >
          {open ? countLabel(errors.length) : newest.message}
        </button>
        {!open && <ActionButton error={newest} />}
        {(errors.length > 1 || open) && (
          <button
            type="button"
            aria-expanded={open}
            onClick={toggle}
            className={`${BUTTON_GHOST_SM.replace("max-md:text-[15px]", "max-md:text-[13px]")} shrink-0 whitespace-nowrap max-md:px-2`}
          >
            {open ? "Close" : countLabel(errors.length)}
            <Chevron className="size-4" aria-hidden />
          </button>
        )}
        {!open && (
          <CloseButton
            error={newest}
            onClick={() => {
              dismissError(newest.id);
              shrinkErrors();
            }}
          />
        )}
      </div>
    </div>
  );
}

/** In the header: how many errors are left once the line shrinks, or while a connection bar has its slot. */
export function ErrorCount() {
  const { errors, line, open } = useErrorLog();
  const connection = useConnectionBanner();
  if (errors.length === 0 || (line && connection === null)) return null;
  return <CountButton count={errors.length} open={open} />;
}

function CountButton({ count, open }: { count: number; open: boolean }) {
  const ref = useFocusHandoff<HTMLButtonElement>();
  return (
    <button
      ref={ref}
      type="button"
      data-error-ui
      data-error-anchor
      data-testid="error-count"
      aria-expanded={open}
      aria-label={open ? countLabel(count) : `Show ${countLabel(count)}`}
      onFocus={noteFocusBefore}
      onClick={() => setErrorsOpen(!open)}
      className="relative flex h-8 shrink-0 cursor-pointer items-center gap-1 rounded-md px-2 text-meta font-semibold tabular-nums text-status-error-text hover:bg-surface-700/50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500 max-md:h-10 max-md:min-w-11 max-md:justify-center max-md:rounded-full max-md:float-control max-md:after:absolute max-md:after:-inset-0.5"
    >
      <CircleAlert className="size-4" aria-hidden />
      {count}
    </button>
  );
}

/** Every error until it is closed, under the line or the number that opened it. */
export function ErrorList() {
  const { errors, open } = useErrorLog();
  return open && createPortal(<List errors={errors} />, document.body);
}

function List({ errors }: { errors: readonly AppError[] }) {
  const ref = useFocusHandoff<HTMLDivElement>();
  // Every render: a new error or the connection coming back swaps the number for the line.
  useLayoutEffect(() => {
    const place = () => {
      const anchor = errorAnchor();
      if (anchor) ref.current!.style.top = `${anchor.getBoundingClientRect().bottom + 10}px`;
    };
    place();
    window.addEventListener("resize", place);
    return () => window.removeEventListener("resize", place);
  });
  // Modal to the keyboard, so a dialog under it does not take Tab back.
  useFocusTrap(() => ref.current);
  useLayoutEffect(() => {
    ref.current?.focus({ preventScroll: true });
    const onDown = (e: PointerEvent) => {
      if (!(e.target as Element).closest("[data-error-ui]")) setErrorsOpen(false);
    };
    // Capture, so Escape closes the list and not the dialog or page under it.
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      e.stopPropagation();
      setErrorsOpen(false);
    };
    window.addEventListener("pointerdown", onDown, true);
    window.addEventListener("keydown", onKey, true);
    return () => {
      window.removeEventListener("pointerdown", onDown, true);
      window.removeEventListener("keydown", onKey, true);
    };
  }, [ref]);

  return (
    <div
      ref={ref}
      role="dialog"
      aria-modal="true"
      aria-label="Errors"
      tabIndex={-1}
      data-error-ui
      data-testid="error-list"
      onFocus={noteFocusBefore}
      className={`${MENU} !py-0 fixed right-2 z-[95] w-[34rem] max-md:inset-x-3 max-md:w-auto max-md:rounded-2xl max-h-[60dvh] overflow-y-auto outline-none`}
    >
      <ul className={ROWS}>
        {errors.map((e) => (
          <li key={e.id} className="flex items-start gap-2 py-1.5 pl-3 pr-1.5">
            <div className="min-w-0 flex-1 py-1">
              <p id={messageId(e)} className="break-words text-[13px] md:text-body leading-snug text-text-primary">
                {e.message}
              </p>
              <p className="mt-0.5 text-meta text-text-secondary">
                {new Date(e.at).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })}
                {e.count > 1 && <span className="font-semibold text-status-error-text"> · ×{e.count}</span>}
              </p>
            </div>
            <ActionButton error={e} />
            <CloseButton
              error={e}
              onClick={(click) => {
                const closes = Array.from(ref.current!.querySelectorAll<HTMLElement>("[data-error-close]"));
                const at = closes.indexOf(click.currentTarget);
                (closes[at + 1] ?? closes[at - 1])?.focus();
                dismissError(e.id);
              }}
            />
          </li>
        ))}
      </ul>
      <div className="flex justify-end border-t border-surface-700/40 p-1.5">
        <button type="button" onClick={clearErrors} className={BUTTON_GHOST_SM}>
          Clear all
        </button>
      </div>
    </div>
  );
}

/** Reads each error out once. Always mounted and apart from the line, which comes, goes and changes its text. */
export function ErrorAnnouncer() {
  const { errors, line, announced } = useErrorLog();
  return (
    <div aria-live="assertive" data-testid="error-announcer" className="sr-only">
      {line && announced && errors.includes(announced) && (
        <span key={`${announced.id}-${announced.count}`}>{announced.message}</span>
      )}
    </div>
  );
}
