import {
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useState,
  type CSSProperties,
  type KeyboardEvent,
  type MouseEvent,
  type ReactNode,
  type RefObject,
} from "react";
import { Check } from "lucide-react";
import { CloseButton } from "./Dialog";
import { createPortal, flushSync } from "react-dom";
import { useFocusTrap } from "../hooks/useFocusTrap";
import { useSwipeToClose } from "../hooks/useSwipeToClose";
import {
  BACKDROP,
  MENU,
  MENU_HEADING,
  MENU_ITEM,
  MENU_ITEM_DANGER,
  MENU_PHONE,
  MENU_SEPARATOR,
  SHEET,
  SHEET_HANDLE,
} from "../lib/surfaces";
import { isDragActive } from "../lib/menuBus";
import { moveMenuFocus } from "./menuFocus";

// Below Tailwind's `md`, where `sheetOnMobile` docks the menu as a sheet.
const MOBILE_QUERY = "(max-width: 767.98px)";

/** The Escape that closed a menu stays that menu's until its keyup: its repeats reach nothing underneath. */
function keepHeldEscape() {
  const swallow = (e: globalThis.KeyboardEvent) => {
    if (e.key !== "Escape" || !e.repeat) return;
    e.preventDefault();
    e.stopImmediatePropagation();
  };
  const release = (e: globalThis.KeyboardEvent) => {
    if (e.key !== "Escape") return;
    window.removeEventListener("keydown", swallow, true);
    window.removeEventListener("keyup", release, true);
  };
  window.addEventListener("keydown", swallow, true);
  window.addEventListener("keyup", release, true);
}

/** A phone's floating menu is frosted; a menu docked as a sheet takes SHEET instead. */

export function ContextMenu({
  menu,
  menuRef,
  testId,
  minWidth = "min-w-[190px]",
  sheetOnMobile = false,
  role,
  label,
  heading,
  onClose,
  returnFocusTo,
  children,
}: {
  menu: { x: number; y: number };
  menuRef: RefObject<HTMLDivElement | null>;
  testId?: string;
  minWidth?: string;
  /** Below `md`, dock to the bottom edge over a backdrop instead of floating at the pointer. */
  sheetOnMobile?: boolean;
  /** For a menu whose items carry `menuitem` roles; a phone sheet is a dialog regardless. */
  role?: "menu";
  /** Accessible name of the sheet dialog. */
  label?: string;
  /** Sticky title row; on the phone sheet it carries the grab handle and a close button. */
  heading?: ReactNode;
  /** Escape, the close button, and a swipe down on the sheet header close it. */
  onClose?: () => void;
  /** Where focus returns on close, when nothing else took it. */
  returnFocusTo?: RefObject<HTMLElement | null>;
  children: ReactNode;
}) {
  // Only the phone layout is a modal sheet; the desktop menu stays a plain floating menu.
  const [modal] = useState(
    () => sheetOnMobile && typeof window !== "undefined" && !!window.matchMedia?.(MOBILE_QUERY).matches,
  );
  // The mode is fixed at open, so crossing the breakpoint closes the menu rather than
  // leaving a desktop menu modal or a phone sheet without containment.
  useEffect(() => {
    if (!sheetOnMobile || !onClose || typeof window === "undefined") return;
    const query = window.matchMedia?.(MOBILE_QUERY);
    query?.addEventListener?.("change", onClose);
    return () => query?.removeEventListener?.("change", onClose);
  }, [sheetOnMobile, onClose]);
  // The dialogs already open when the menu opened. Any other one is in front of it.
  const [dialogsBehind] = useState(() => new Set(document.querySelectorAll('[aria-modal="true"]')));
  // A desktop menu leaves focus where it was, so its own onKeyDown never sees Escape. Listen in
  // the capture phase, so the key closes the menu and reaches nothing behind it.
  // The openers have no Escape handler of their own: whoever is in front is decided here only.
  useEffect(() => {
    if (modal || !onClose) return;
    const closeOnEscape = (e: globalThis.KeyboardEvent) => {
      // A drag cancels first, also one a menu was opened over (Shift+F10).
      if (e.key !== "Escape" || isDragActive()) return;
      // A held key closes one surface only: each needs its own press. Stopped before the yields below,
      // or the handler of a focused row would close this menu on the repeat.
      if (e.repeat) {
        e.preventDefault();
        e.stopPropagation();
        return;
      }
      // A surface in front of the menu takes Escape first: a dialog, even one that left focus behind (Help),
      // an open dropdown, even after focus tabbed out of it (the terminal switcher), or the popover holding
      // focus. A text field behind the menu, such as the sidebar filter, waits its turn.
      const popover = e.target instanceof Element ? e.target.closest('[data-owns-escape="open"]') : null;
      if (popover && popover !== menuRef.current && !popover.matches("input")) return;
      const dropdowns = [...document.querySelectorAll('[role="menu"][data-owns-escape="open"]')];
      if (dropdowns.some((d) => d !== menuRef.current)) return;
      if ([...document.querySelectorAll('[aria-modal="true"]')].some((d) => !dialogsBehind.has(d))) return;
      e.preventDefault();
      e.stopPropagation();
      // Some callers focus their opener on close; focus already outside the menu stays put.
      const active = document.activeElement;
      const inside = menuRef.current?.contains(active) ?? false;
      const outside = active instanceof HTMLElement && active !== document.body && !inside;
      keepHeldEscape();
      if (!inside) {
        onClose();
        if (outside) active.focus({ preventScroll: true });
        return;
      }
      // The focused item goes with the menu. Close it now, so a caller that knows its opener (the ⋯ of a
      // session row) has focused it before the fallback.
      flushSync(onClose);
      const next = document.activeElement;
      if (!next || next === document.body) returnFocusTo?.current?.focus({ preventScroll: true });
    };
    // On window, so it runs before the app shortcuts, which capture on document.
    window.addEventListener("keydown", closeOnEscape, true);
    return () => window.removeEventListener("keydown", closeOnEscape, true);
  }, [modal, menuRef, onClose, returnFocusTo, dialogsBehind]);
  // Focus enters on open and goes back to the trigger on close, unless the closing click
  // already focused something else.
  useLayoutEffect(() => {
    if (!modal) return;
    const el = menuRef.current;
    const trigger = returnFocusTo?.current;
    el?.querySelector<HTMLElement>("button:not([disabled])")?.focus({ preventScroll: true });
    return () => {
      const active = document.activeElement;
      if (!active || active === document.body || el?.contains(active)) {
        trigger?.focus({ preventScroll: true });
      }
    };
  }, [modal, menuRef, returnFocusTo]);

  // Modal sheet: Tab and Shift+Tab wrap instead of leaving for the page behind.
  useFocusTrap(() => menuRef.current, { active: modal });
  const swipe = useSwipeToClose(menuRef, modal ? onClose : undefined);

  // `!` overrides the pointer position and height cap set inline.
  const sheet = sheetOnMobile
    ? " max-md:!left-0 max-md:!top-auto max-md:bottom-0 max-md:w-full max-md:!max-h-[85dvh] max-md:pb-[max(0.5rem,env(safe-area-inset-bottom))]"
    : "";
  const surface = modal ? `${SHEET} py-1` : `${MENU} ${MENU_PHONE}`;
  return createPortal(
    <>
      {/* Taps on the backdrop fall through to the hook's outside-click close. */}
      {sheetOnMobile && <div className={`md:hidden fixed inset-0 z-50 ${BACKDROP}`} aria-hidden="true" />}
      <div
        ref={menuRef}
        data-testid={testId}
        role={modal ? "dialog" : role}
        aria-modal={modal || undefined}
        // It closes on Escape itself, so the app-wide Escape leaves the surface behind it alone.
        data-owns-escape={onClose ? "open" : undefined}
        aria-label={modal ? label : undefined}
        // The browser's own menu never opens over this one.
        onContextMenu={(e) => e.preventDefault()}
        onKeyDown={(e) => {
          // Only the sheet: the window listener above decides for a desktop menu, also when it leaves the key
          // to a surface in front.
          if (modal && e.key === "Escape" && onClose && !isDragActive()) {
            e.preventDefault();
            keepHeldEscape();
            onClose();
          }
        }}
        className={`fixed z-50 ${surface} ${minWidth} overflow-y-auto overscroll-contain${sheet}`}
        style={{ left: menu.x, top: menu.y, maxHeight: "calc(100dvh - 16px)" }}
      >
        {(heading != null || sheetOnMobile) && (
          <div {...swipe} className="sticky top-0 z-10 bg-surface-800 max-md:-mt-1 max-md:touch-none">
            {sheetOnMobile && <div className={`md:hidden mb-1 ${SHEET_HANDLE}`} aria-hidden="true" />}
            <div className="flex items-center gap-2 px-3 pt-1.5 pb-1 max-md:pt-0">
              <div className="min-w-0 flex-1">{heading}</div>
              {sheetOnMobile && onClose && (
                <span className="md:hidden flex">
                  <CloseButton onClick={onClose} testId={`${testId}-close`} />
                </span>
              )}
            </div>
          </div>
        )}
        {children}
      </div>
    </>,
    document.body,
  );
}

/** One row of a menu. `role` and `checked` make it a menu item, or one of a set of choices with a check on
 *  the current one; icons take the menu's size whatever their own. */
export function MenuItem({
  onClick,
  href,
  target,
  testId,
  ariaLabel,
  icon,
  indent = false,
  danger = false,
  role,
  checked,
  disabled,
  disabledBy,
  tabIndex,
  ariaExpanded,
  ariaControls,
  detail,
  trailing,
  className = "",
  children,
}: {
  onClick: (e: MouseEvent<HTMLElement>) => void;
  /** Makes the item a real link, which Back returns from and the browser can open in a new tab. Not while it is
   *  unavailable. */
  href?: string;
  /** Where that link opens, for one that leaves the dashboard. */
  target?: string;
  testId?: string;
  /** Where the visible text leaves out what an icon shows. */
  ariaLabel?: string;
  icon?: ReactNode;
  indent?: boolean;
  /** For an item that removes or stops something. */
  danger?: boolean;
  role?: "menuitem" | "menuitemradio" | "menuitemcheckbox";
  checked?: boolean;
  disabled?: boolean;
  /** The id of a line saying why the item is unavailable. Unlike `disabled`, the item stays focusable and
   *  announced, as aria-disabled and described by that line, and a click does nothing. */
  disabledBy?: string;
  tabIndex?: number;
  /** For an item that discloses a group, e.g. "More". */
  ariaExpanded?: boolean;
  ariaControls?: string;
  /** A second line under the label; screen readers get it as the item's description. */
  detail?: ReactNode;
  /** Quiet text at the row's end, such as a state. */
  trailing?: ReactNode;
  /** Layout only, such as a sticky footer row; the look comes from MENU_ITEM. */
  className?: string;
  children: ReactNode;
}) {
  const detailId = useId();
  const base = danger ? MENU_ITEM_DANGER : MENU_ITEM;
  const look = indent ? base.replace("px-3", "pl-6 pr-3") : base;
  const describedBy = [disabledBy, detail ? detailId : undefined].filter(Boolean).join(" ");
  const props = {
    onClick: disabledBy ? undefined : onClick,
    "data-testid": testId,
    "aria-label": ariaLabel,
    role,
    "aria-checked": checked,
    "aria-disabled": disabledBy ? true : undefined,
    tabIndex,
    "aria-expanded": ariaExpanded,
    "aria-controls": ariaControls,
    "aria-describedby": describedBy || undefined,
    className:
      `${disabledBy ? `${look.replace("cursor-pointer", "cursor-not-allowed")} opacity-40` : look} ${className}`.trimEnd(),
  };
  const content = (
    <>
      {icon != null && (
        <span className="flex shrink-0 [&>*]:size-4 max-md:[&>*]:size-[18px]" aria-hidden="true">
          {icon}
        </span>
      )}
      <span className="min-w-0 flex-1">
        <span className="block truncate">{children}</span>
        {/* Out of the name, so it reads once, as the description. */}
        {detail && (
          <span id={detailId} aria-hidden="true" className="block truncate text-meta text-text-secondary">
            {detail}
          </span>
        )}
      </span>
      {trailing != null && (
        <span className="shrink-0 font-mono text-[11px] md:text-meta text-text-dim">{trailing}</span>
      )}
      {checked && <Check className="size-4 shrink-0 text-text-primary" strokeWidth={2} aria-hidden />}
    </>
  );
  return href === undefined || disabled || disabledBy ? (
    <button type="button" disabled={disabled} {...props}>
      {content}
    </button>
  ) : (
    // The browser's own link menu, with "open in new tab", stays available inside a sheet.
    <a
      href={href}
      target={target}
      rel={target && "noopener noreferrer"}
      onContextMenu={(e) => e.stopPropagation()}
      onKeyDown={(e) => {
        // A menu item answers Space too, which a link does not.
        if (e.key !== " ") return;
        e.preventDefault();
        e.currentTarget.click();
      }}
      {...props}
    >
      {content}
    </a>
  );
}

export function MenuSeparator() {
  return <div role="separator" className={MENU_SEPARATOR} />;
}

/** `decorative` for a heading a labelled group already names. */
export function MenuHeading({ decorative = false, children }: { decorative?: boolean; children: ReactNode }) {
  return (
    <div className={MENU_HEADING} aria-hidden={decorative || undefined}>
      {children}
    </div>
  );
}

/** A labelled row of inline choices, replacing a heading plus one item per option. */
export function MenuChoiceRow({ label, hint, children }: { label: string; hint?: string; children: ReactNode }) {
  return (
    <div className="px-3 py-1.5">
      <div className="flex items-center gap-2">
        <span className="w-12 shrink-0 text-meta text-text-secondary">{label}</span>
        <div className="flex flex-1 flex-wrap items-center">{children}</div>
      </div>
      {hint && <p className="mt-1 pl-14 text-meta text-text-secondary">{hint}</p>}
    </div>
  );
}

/** A dropdown's list, placed by `className` against its trigger. Arrow, Home and End move among the items,
 *  and `initialFocus` picks the one focused as it opens. */
export function DropdownMenu({
  menuRef,
  id,
  label,
  labelledBy,
  describedBy,
  testId,
  className,
  style,
  initialFocus,
  phoneGlass = true,
  onKeyDown = moveMenuFocus,
  children,
}: {
  menuRef?: RefObject<HTMLDivElement | null>;
  id?: string;
  label?: string;
  labelledBy?: string;
  /** A line inside the menu that says why its choices are unavailable. */
  describedBy?: string;
  testId?: string;
  /** Position, width and height cap. */
  className: string;
  style?: CSSProperties;
  /** `checked` falls back to the first item when none is checked. */
  initialFocus?: "first" | "last" | "checked";
  /** Frosted on a phone, as DESIGN.md has a phone's menus; off for one inside a sheet or panel. */
  phoneGlass?: boolean;
  onKeyDown?: (e: KeyboardEvent<HTMLDivElement>) => void;
  children: ReactNode;
}) {
  const [focusAt] = useState(initialFocus);
  const attach = useCallback(
    (el: HTMLDivElement | null) => {
      if (menuRef) menuRef.current = el;
      if (!el || !focusAt || el.contains(document.activeElement)) return;
      const items = [...el.querySelectorAll<HTMLElement>(MENU_ITEMS)];
      const pick =
        focusAt === "last"
          ? items[items.length - 1]
          : ((focusAt === "checked" ? items.find((i) => i.getAttribute("aria-checked") === "true") : undefined) ??
            items[0]);
      pick?.focus({ preventScroll: true });
    },
    [menuRef, focusAt],
  );
  return (
    <div
      ref={attach}
      id={id}
      role="menu"
      aria-label={label}
      aria-labelledby={labelledBy}
      aria-describedby={describedBy}
      data-testid={testId}
      data-owns-escape="open"
      onKeyDown={onKeyDown}
      style={style}
      className={`${MENU} ${phoneGlass ? MENU_PHONE : ""} overflow-y-auto overscroll-contain animate-fade-in ${className}`}
    >
      {children}
    </div>
  );
}

const MENU_ITEMS = '[role^="menuitem"]:not(:disabled)';
