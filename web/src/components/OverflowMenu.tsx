import { Fragment, useEffect, useLayoutEffect, useRef, useState, type MouseEvent, type RefObject } from "react";
import { type LucideIcon } from "lucide-react";
import { DropdownMenu, MenuItem, MenuSeparator } from "./ContextMenu";
import { StrokeIcon } from "./icons";
import { useFitInList } from "./sidebar/useFitInList";
import { menuBus } from "../lib/menuBus";

export interface OverflowItem {
  label: string;
  /** For a `keepOpen` item, a returned note replaces its detail, and is announced, until the next tap without one. */
  onClick: (e: MouseEvent<HTMLElement>) => void | string;
  /** Makes the item a real link, as `MenuItem` takes it. */
  href?: string;
  target?: string;
  /** Identity across renders, when the label alone could name another Session's item. Defaults to the label. */
  id?: string;
  /** A second line under the label, such as the branch Copy branch copies. */
  detail?: string;
  icon?: LucideIcon;
  /** Starts a new group with a rule above it. */
  separated?: boolean;
  /** Makes the item one of a set of choices; true marks the current one. */
  checked?: boolean;
  /** The menu stays open after a tap, and a change to `detail` after one is announced. */
  keepOpen?: boolean;
  /** It opens a dialog that gives the focus back. The menu's button takes the focus first, since the item is gone by then. */
  opensDialog?: boolean;
  /** Announced when a tap's item loses its detail, which would otherwise go silently. */
  detailClearedText?: string;
  /** What a change of `detail` after a tap announces, when not the detail itself; null announces nothing. */
  spoken?: string | null;
}

/** Opens the menu whose `openOn` names it, as a phone's left swipe opens the header's ⋯. */
export const OPEN_HEADER_MENU_EVENT = "aoe:open-header-menu";

interface Props {
  items: OverflowItem[];
  /** Phones show the trigger as a round floating control and the menu as a larger frosted list. */
  phoneFloating?: boolean;
  /** A window event that opens the menu. */
  openOn?: string;
  /** The trigger's name, when the page has more than one ⋯. */
  label?: string;
}

/** How long the live region stays blank before a repeated note is restored, so it is announced again. */
export const REPEAT_ANNOUNCE_GAP_MS = 100;

const GAP_PX = 8;
/** One row with the menu's padding and border: with less room above the composer, the menu covers part of it. */
const MIN_ROOM_PX = 58;

/** Measures how tall a phone's menu can be and still end above the composer, or the screen's edge without one. */
function useRoomAboveComposer(ref: RefObject<HTMLElement | null>, open: boolean, items: OverflowItem[]) {
  useLayoutEffect(() => {
    const menu = ref.current;
    if (!open || !menu) return;
    const viewport = window.visualViewport;
    let watched: Element | undefined;
    const fit = () => {
      // Kept views and an open file leave composers mounted but not shown.
      const composer = [...document.querySelectorAll("[data-composer-bar]")].find(
        (el) => el.getClientRects().length > 0 && getComputedStyle(el).visibility !== "hidden",
      );
      // A /clear remounts it. Observing the same one again would report it again, every frame.
      if (composer && composer !== watched) sizes.observe((watched = composer), { box: "border-box" });
      const inset = parseFloat(getComputedStyle(menu).getPropertyValue("--safe-area-bottom")) || 0;
      const visible = viewport ? viewport.offsetTop + viewport.height : window.innerHeight;
      const top = menu.getBoundingClientRect().top + GAP_PX;
      const screen = visible - inset - top;
      const above = composer ? Math.max(MIN_ROOM_PX, composer.getBoundingClientRect().top - top) : screen;
      menu.style.setProperty("--menu-room", `${Math.max(0, Math.min(screen, above))}px`);
    };
    const sizes = new ResizeObserver(fit);
    fit();
    // A lazy or new view mounts its composer under an open menu, which no size change reports.
    const mounts = new MutationObserver(() => {
      // A streaming terminal mutates all the time: with no composer at all, do nothing.
      if (!watched?.isConnected && document.querySelector("[data-composer-bar]")) fit();
    });
    mounts.observe(document.body, { childList: true, subtree: true });
    viewport?.addEventListener("resize", fit);
    viewport?.addEventListener("scroll", fit);
    return () => {
      sizes.disconnect();
      mounts.disconnect();
      viewport?.removeEventListener("resize", fit);
      viewport?.removeEventListener("scroll", fit);
    };
    // The items change with the Session, which may show another kept view's composer.
  }, [ref, open, items]);
}

export function OverflowMenu({ items, phoneFloating = false, openOn, label = "More options" }: Props) {
  const [open, setOpen] = useState(false);
  // The kept-open item last tapped: the detail last announced (at first, the one tapped), what was said, and the note
  // its tap returned. Each later detail is compared with the last one said, so A, B, then A again announces A.
  // `hold` blanks the region while a repeat of the note it holds waits to be restored.
  const [tapped, setTapped] = useState<{
    id: string;
    detail?: string;
    said: string;
    note?: string;
    hold?: boolean;
  } | null>(null);
  const repeatTimer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  useEffect(() => () => clearTimeout(repeatTimer.current), []);
  const tappedItem = tapped ? items.find((i) => (i.id ?? i.label) === tapped.id) : undefined;
  // Closed, or the item is gone, as when the Session changed: nothing later is this tap's result.
  if (tapped && (!open || !tappedItem)) setTapped(null);
  else if (tapped && tappedItem && !tapped.note && tappedItem.detail !== tapped.detail)
    setTapped({
      ...tapped,
      detail: tappedItem.detail,
      said:
        tappedItem.spoken === null
          ? tapped.said
          : (tappedItem.spoken ?? tappedItem.detail ?? tappedItem.detailClearedText ?? ""),
    });
  const announcement = tapped?.hold ? "" : (tapped?.note ?? tapped?.said ?? "");
  const ref = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  useRoomAboveComposer(menuRef, open && phoneFloating, items);
  // A focused item can leave while the menu is open, as when a plugin withdraws its link; focus stays in the menu.
  const focusedItem = useRef<EventTarget & Element>(null);
  useLayoutEffect(() => {
    if (!focusedItem.current || focusedItem.current.isConnected) return;
    focusedItem.current = null;
    if (document.activeElement && document.activeElement !== document.body) return;
    menuRef.current?.querySelector<HTMLElement>('[role^="menuitem"]')?.focus();
  });
  // Only the sidebar's opens inside a scrolling list, whose end then takes over from the composer.
  useFitInList(menuRef, open && phoneFloating);

  useEffect(() => {
    if (!openOn) return;
    const show = () => setOpen(true);
    window.addEventListener(openOn, show);
    return () => window.removeEventListener(openOn, show);
  }, [openOn]);

  useEffect(() => {
    if (!open) return;
    const close = () => setOpen(false);
    // A pointer, not a mouse, event: iOS fires no mousedown for a tap on something that isn't clickable.
    const onDocClick = (e: PointerEvent) => {
      if (ref.current && !ref.current.contains(e.target as Node)) setOpen(false);
    };
    const onKeydown = (e: KeyboardEvent) => {
      if (e.key === "Escape") setOpen(false);
    };
    document.addEventListener("pointerdown", onDocClick);
    document.addEventListener("keydown", onKeydown);
    // A context menu opened from the keyboard replaces this one, as in useOutsideDismiss.
    menuBus.addEventListener("close", close);
    return () => {
      document.removeEventListener("pointerdown", onDocClick);
      document.removeEventListener("keydown", onKeydown);
      menuBus.removeEventListener("close", close);
    };
  }, [open]);

  return (
    <div
      ref={ref}
      className="relative"
      onFocus={(e) => {
        if (menuRef.current?.contains(e.target)) focusedItem.current = e.target;
      }}
      onBlur={(e) => {
        if (focusedItem.current === e.target) focusedItem.current = null;
      }}
    >
      <button
        ref={triggerRef}
        onClick={() => setOpen((o) => !o)}
        className={`w-8 h-8 flex items-center justify-center rounded-md cursor-pointer text-text-muted hover:text-text-secondary hover:bg-surface-700/50 transition-colors ${
          phoneFloating
            ? "max-md:relative max-md:w-10 max-md:h-10 max-md:rounded-full max-md:float-control max-md:tap-44 max-md:text-text-secondary"
            : ""
        }`}
        aria-label={label}
        aria-haspopup="menu"
        aria-expanded={open}
      >
        <StrokeIcon size={16} strokeWidth="1.5">
          <circle cx="5" cy="12" r="1.5" />
          <circle cx="12" cy="12" r="1.5" />
          <circle cx="19" cy="12" r="1.5" />
        </StrokeIcon>
      </button>

      {open && phoneFloating && (
        // On a phone the tap that closes the menu lands here, not on whatever is under it.
        <div
          aria-hidden
          data-testid="overflow-menu-backdrop"
          className="md:hidden fixed inset-0 z-40 pointer-events-auto"
          onClick={() => setOpen(false)}
        />
      )}
      {open && (
        <DropdownMenu
          menuRef={menuRef}
          phoneGlass={phoneFloating}
          className={`absolute right-0 top-full mt-1 min-w-[180px] z-50 ${
            phoneFloating
              ? "max-md:mt-2 max-md:min-w-[min(240px,calc(100vw-1.5rem))] max-md:max-w-[calc(100vw-1.5rem)] max-md:max-h-(--menu-room)"
              : ""
          }`}
        >
          {items.map(
            ({
              label,
              id = label,
              onClick,
              href,
              target,
              detail,
              icon: Icon,
              separated,
              checked,
              keepOpen,
              opensDialog,
            }) => (
              <Fragment key={id}>
                {separated && <MenuSeparator />}
                <MenuItem
                  role={checked === undefined ? "menuitem" : "menuitemradio"}
                  checked={checked}
                  href={href}
                  target={target}
                  icon={Icon && <Icon strokeWidth={1.6} />}
                  detail={(tapped?.id === id && tapped.note) || detail}
                  onClick={(e) => {
                    // Safari focuses no clicked item: then the focus stays with whatever has it.
                    if (opensDialog && ref.current?.contains(document.activeElement)) triggerRef.current?.focus();
                    const note = onClick(e);
                    if (!keepOpen) return setOpen(false);
                    clearTimeout(repeatTimer.current);
                    const repeat = !!note && note === announcement;
                    setTapped({ id, detail, said: "", note: note || undefined, hold: repeat });
                    if (repeat)
                      repeatTimer.current = setTimeout(
                        () => setTapped((t) => t && { ...t, hold: false }),
                        REPEAT_ANNOUNCE_GAP_MS,
                      );
                  }}
                >
                  {label}
                </MenuItem>
              </Fragment>
            ),
          )}
        </DropdownMenu>
      )}
      <span className="sr-only" aria-live="polite" aria-atomic="true" data-testid="overflow-menu-live-region">
        {announcement}
      </span>
    </div>
  );
}
