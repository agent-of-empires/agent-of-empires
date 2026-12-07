import { Fragment, useEffect, useRef, useState } from "react";
import { type TourAnchorId } from "../lib/tourSteps";
import { type LucideIcon } from "lucide-react";
import { DropdownMenu, MenuItem, MenuSeparator } from "./ContextMenu";
import { StrokeIcon } from "./icons";

export interface OverflowItem {
  label: string;
  /** For a `keepOpen` item, a returned note replaces its detail, and is announced, until the next tap without one. */
  onClick: () => void | string;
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
  /** Tour anchor attached to the trigger button (the stable, always-rendered
   *  element), so the tour can point at the menu without it being open. */
  triggerDataTour?: TourAnchorId;
  /** A window event that opens the menu. */
  openOn?: string;
}

/** How long the live region stays blank before a repeated note is restored, so it is announced again. */
export const REPEAT_ANNOUNCE_GAP_MS = 100;

export function OverflowMenu({ items, triggerDataTour, phoneFloating = false, openOn }: Props) {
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

  useEffect(() => {
    if (!openOn) return;
    const show = () => setOpen(true);
    window.addEventListener(openOn, show);
    return () => window.removeEventListener(openOn, show);
  }, [openOn]);

  useEffect(() => {
    if (!open) return;
    // A pointer, not a mouse, event: iOS fires no mousedown for a tap on something that isn't clickable.
    const onDocClick = (e: PointerEvent) => {
      if (ref.current && !ref.current.contains(e.target as Node)) setOpen(false);
    };
    const onKeydown = (e: KeyboardEvent) => {
      if (e.key === "Escape") setOpen(false);
    };
    document.addEventListener("pointerdown", onDocClick);
    document.addEventListener("keydown", onKeydown);
    return () => {
      document.removeEventListener("pointerdown", onDocClick);
      document.removeEventListener("keydown", onKeydown);
    };
  }, [open]);

  return (
    <div ref={ref} className="relative">
      <button
        onClick={() => setOpen((o) => !o)}
        data-tour={triggerDataTour}
        className={`w-8 h-8 flex items-center justify-center rounded-md cursor-pointer text-text-muted hover:text-text-secondary hover:bg-surface-700/50 transition-colors ${
          phoneFloating
            ? "max-md:w-10 max-md:h-10 max-md:rounded-full max-md:float-control max-md:text-text-secondary"
            : ""
        }`}
        aria-label="More options"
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
          phoneGlass={phoneFloating}
          className={`absolute right-0 top-full mt-1 min-w-[180px] z-50 ${
            phoneFloating
              ? "max-md:mt-2 max-md:min-w-[min(240px,calc(100vw-1.5rem))] max-md:max-w-[calc(100vw-1.5rem)] max-md:max-h-[calc(100dvh-7rem)]"
              : ""
          }`}
        >
          {items.map(({ label, id = label, onClick, detail, icon: Icon, separated, checked, keepOpen }) => (
            <Fragment key={id}>
              {separated && <MenuSeparator />}
              <MenuItem
                role={checked === undefined ? "menuitem" : "menuitemradio"}
                checked={checked}
                icon={Icon && <Icon strokeWidth={1.6} />}
                detail={(tapped?.id === id && tapped.note) || detail}
                onClick={() => {
                  const note = onClick();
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
          ))}
        </DropdownMenu>
      )}
      <span className="sr-only" aria-live="polite" aria-atomic="true" data-testid="overflow-menu-live-region">
        {announcement}
      </span>
    </div>
  );
}
