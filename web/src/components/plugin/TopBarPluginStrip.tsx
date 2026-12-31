import { useCallback, useEffect, useLayoutEffect, useRef, useState, type ReactNode, type RefObject } from "react";
import { useLocation } from "react-router-dom";

import type { PluginPage, PluginUiEntry } from "../../lib/api";
import { fitCount, naturalWidth } from "../../lib/overflowFit";
import { chipEntries, entryKey } from "../../lib/pluginUi";
import { headerPages, pageCount, pageName, pluginPagePath } from "../../lib/pluginPages";
import { usePluginPages, usePluginUiEntries } from "../../lib/pluginUiContext";
import { requestNavigate } from "../../lib/sessionRoute";
import { MENU, MENU_ITEM, MENU_PHONE } from "../../lib/surfaces";
import { PageRowTitle, PluginPageButton } from "./PluginPageButtons";
import { EntryBadge } from "./PluginSlots";

// Match the row's `gap-1.5` and the more chip's `w-8`.
const GAP = 6;
const MORE_W = 32;

// On a phone each badge link or cycling chip takes a tap 44px high, reaching halfway into the gap on each side, so it
// never covers a neighbouring chip; chips are at least 38px wide so it is also 44px across. A chip's own truncation
// clip would cut the area off.
const PHONE_TAP =
  "max-md:[&_:is(a,button)]:relative max-md:[&_:is(a,button)]:min-w-[38px] max-md:[&_:is(a,button)]:justify-center max-md:[&_:is(a,button)]:overflow-visible max-md:[&_:is(a,button)]:after:absolute max-md:[&_:is(a,button)]:after:-inset-x-[3px] max-md:[&_:is(a,button)]:after:top-1/2 max-md:[&_:is(a,button)]:after:h-11 max-md:[&_:is(a,button)]:after:-translate-y-1/2 max-md:[&_:is(a,button)]:after:content-['']";

const CONTROL = "a, button";
const controls = (box: Element | null | undefined): HTMLElement[] =>
  !box ? [] : box.matches(CONTROL) ? [box as HTMLElement] : [...box.querySelectorAll<HTMLElement>(CONTROL)];

/** How far `title` is above its minimum width, or null when that minimum is not a length this can read. Resolves the
 *  `min(8rem, 100%)` form, which computed styles keep as an expression, against the parent's width. */
function titleSlack(title: Element): number | null {
  const min = getComputedStyle(title).minWidth;
  const base = title.parentElement?.clientWidth ?? 0;
  const terms: number[] = [];
  for (const term of (/^min\((.*)\)$/.exec(min)?.[1] ?? min).split(",")) {
    const value = /^\s*([\d.]+)(px|%)\s*$/.exec(term);
    if (!value?.[1]) return null;
    terms.push(value[2] === "%" ? (parseFloat(value[1]) / 100) * base : parseFloat(value[1]));
  }
  return Math.max(0, title.getBoundingClientRect().width - Math.min(...terms));
}

type Item = { key: string; page: PluginPage; entry?: never } | { key: string; entry: PluginUiEntry; page?: never };

/** The TopBar's plugin page buttons, then its status-bar badges. Whatever does not fit the width the header leaves
 *  them moves, from the end, into a "+N" chip's popover. */
export function TopBarPluginStrip({ floating, sidebarVisible }: { floating: boolean; sidebarVisible: boolean }) {
  const { pathname } = useLocation();
  // A phone's session drawer lists the pages, leaving its header to the badges.
  const allPages = headerPages(usePluginPages(), sidebarVisible);
  const pages = floating ? [] : allPages;
  const uiEntries = usePluginUiEntries();
  const entries = chipEntries(uiEntries, "status-bar");
  const items: Item[] = [
    ...pages.map((page) => ({ key: `page:${pluginPagePath(page)}`, page })),
    ...entries.map((entry) => ({ key: `badge:${entryKey(entry)}`, entry })),
  ];
  const keys = items.map((i) => i.key).join("\n");

  const outerRef = useRef<HTMLDivElement>(null);
  const itemRefs = useRef(new Map<string, HTMLElement>());
  const moreRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  // The strip control focus was last on, so focus can follow it when it hides or unmounts.
  const focusRef = useRef<HTMLElement | null>(null);
  const forgetFocus = useCallback(() => {
    focusRef.current = null;
  }, []);
  const [fit, setFit] = useState({ natural: 0, basis: 0, chrome: 0, count: Infinity, widths: [] as number[] });
  const [open, setOpen] = useState(false);

  useLayoutEffect(() => {
    const outer = outerRef.current;
    if (!outer) return;
    const measure = () => {
      const widths = (keys ? keys.split("\n") : []).map(
        (k) => itemRefs.current.get(k)?.getBoundingClientRect().width ?? 0,
      );
      const cs = getComputedStyle(outer);
      const chrome = ["paddingLeft", "paddingRight", "borderLeftWidth", "borderRightWidth"].reduce(
        (sum, p) => sum + (parseFloat(cs[p as "paddingLeft"]) || 0),
        0,
      );
      // The title beside the strip gives way down to its minimum width; what it holds above that is the strip's too.
      const title = outer.previousElementSibling;
      const slack = title ? titleSlack(title) : 0;
      const avail = outer.getBoundingClientRect().width - chrome + (slack ?? 0);
      const fits = fitCount(widths, avail, GAP, MORE_W);
      // While all fit, an item added later shows from its first paint, so it can take focus as it mounts.
      const count = fits >= widths.length ? Infinity : fits;
      const natural = naturalWidth(widths, GAP);
      // Folded, the strip asks only for what it shows, leaving the rest to the title. Without a known slack it keeps
      // asking for everything, or it could never measure its way back out.
      const basis =
        count === Infinity || slack === null ? natural : naturalWidth(widths.slice(0, count), GAP) + GAP + MORE_W;
      const next = { natural, basis, chrome, count, widths };
      setFit((f) =>
        f.natural === next.natural &&
        f.basis === next.basis &&
        f.chrome === next.chrome &&
        f.count === next.count &&
        f.widths.join() === next.widths.join()
          ? f
          : next,
      );
    };
    measure();
    const ro = new ResizeObserver(measure);
    ro.observe(outer);
    if (outer.previousElementSibling) ro.observe(outer.previousElementSibling);
    itemRefs.current.forEach((el) => ro.observe(el));
    return () => ro.disconnect();
  }, [keys]);

  // A focused control that moved into the popover, or out of it as it closed, passes focus to where it shows now.
  useLayoutEffect(() => {
    const el = focusRef.current;
    if (!el || (el.isConnected && !el.closest("[data-strip-hidden]"))) return;
    const active = document.activeElement;
    if (active && active !== document.body && active !== el) {
      focusRef.current = null;
      return;
    }
    const wasMore = el.matches('[data-testid="topbar-plugin-more"]');
    const key = el.closest<HTMLElement>("[data-strip-key]")?.dataset.stripKey;
    const index = items.findIndex((item) => item.key === key);
    // An item that left the strip, like a sidebar page whose row takes focus back, has nowhere here to go.
    if (index < 0 && !wasMore) {
      focusRef.current = null;
      return;
    }
    // An entry can hold several chips; focus returns to the one that had it.
    const at = Math.max(0, controls(el.closest("[data-strip-key]")).indexOf(el));
    const inMenu = menuRef.current?.querySelector(`[data-strip-key="${CSS.escape(key ?? "")}"]`);
    const shown = items.slice(0, fit.count).flatMap((item) => controls(itemRefs.current.get(item.key)));
    const focusable = wasMore
      ? (moreRef.current ?? shown.at(-1))
      : index < fit.count
        ? controls(itemRefs.current.get(key!))[at]
        : inMenu
          ? controls(inMenu)[at]
          : moreRef.current;
    // None yet when the strip has still to measure an item that mounted hidden; the next commit tries again.
    if (!focusable) return;
    focusRef.current = null;
    focusable.focus();
  });

  const hidden = items.slice(fit.count).filter((_, i) => (fit.widths[fit.count + i] ?? 0) > 0);
  const overflowing = hidden.length > 0;
  if (open && !overflowing) setOpen(false);

  if (items.length === 0) return null;
  const shows = fit.natural > 0;
  return (
    <div
      ref={outerRef}
      data-testid="topbar-plugin-strip"
      data-plugin-strip
      onFocus={(e) => {
        focusRef.current = e.target;
      }}
      onBlur={(e) => {
        if (e.relatedTarget && !e.currentTarget.contains(e.relatedTarget)) focusRef.current = null;
      }}
      style={shows ? { flexBasis: fit.basis + fit.chrome } : undefined}
      className={`flex items-center gap-1.5 min-w-0 shrink grow-0 ml-1.5 ${
        floating && shows ? "max-md:float-control max-md:rounded-full max-md:h-10 max-md:px-1" : ""
      }`}
    >
      {/* Clipped only across, so a badge's tap area can reach above and below the row. */}
      <div className={`relative flex items-center gap-1.5 min-w-0 flex-1 overflow-x-clip ${PHONE_TAP}`}>
        {items.map((item, i) => (
          <span
            key={item.key}
            ref={(el) => {
              if (el) itemRefs.current.set(item.key, el);
              else itemRefs.current.delete(item.key);
            }}
            data-strip-key={item.key}
            data-strip-hidden={i < fit.count ? undefined : ""}
            // Left out, it keeps its width so it can be measured back in, but neither shows nor takes focus.
            className={`flex items-center gap-1.5 shrink-0 empty:hidden ${i < fit.count ? "" : "absolute left-0 top-0 w-max invisible"}`}
          >
            {item.page ? (
              <PluginPageButton
                page={item.page}
                current={pathname === pluginPagePath(item.page)}
                onFocusMissed={(el) => {
                  focusRef.current = el;
                }}
              />
            ) : (
              <EntryBadge entry={item.entry} />
            )}
          </span>
        ))}
      </div>
      {overflowing && (
        <MoreChip
          open={open}
          setOpen={setOpen}
          floating={floating}
          count={hidden.length}
          waiting={hidden.flatMap(({ page }) =>
            page && pageCount(uiEntries, page) ? [pageName(uiEntries, page)] : [],
          )}
          buttonRef={moreRef}
          menuRef={menuRef}
          // Focus stays where a click outside put it, even on nothing.
          onDismissOutside={forgetFocus}
        >
          {hidden.some((i) => i.page) && (
            <nav aria-label="Plugin pages" className="flex flex-col">
              {hidden.map(
                ({ key, page }) =>
                  page && (
                    <button
                      key={key}
                      data-strip-key={key}
                      type="button"
                      className={MENU_ITEM}
                      aria-label={pageName(uiEntries, page)}
                      aria-current={pathname === pluginPagePath(page) ? "page" : undefined}
                      onClick={() => {
                        setOpen(false);
                        requestNavigate(pluginPagePath(page));
                      }}
                    >
                      <PageRowTitle page={page} />
                    </button>
                  ),
              )}
            </nav>
          )}
          {hidden.some((i) => i.entry) && (
            <div className={`flex flex-col px-3 py-2 max-md:py-0 ${PHONE_TAP}`}>
              {hidden.map(
                ({ key, entry }) =>
                  entry && (
                    // One badge a row, 44px high on a phone so each chip's tap area fits its row.
                    <span
                      key={key}
                      data-strip-key={key}
                      className="flex flex-wrap items-center gap-1.5 min-h-7 max-md:min-h-11"
                    >
                      <EntryBadge entry={entry} />
                    </span>
                  ),
              )}
            </div>
          )}
        </MoreChip>
      )}
    </div>
  );
}

function MoreChip({
  open,
  setOpen,
  floating,
  count,
  waiting,
  buttonRef,
  menuRef,
  onDismissOutside,
  children,
}: {
  open: boolean;
  setOpen: (open: boolean | ((o: boolean) => boolean)) => void;
  floating: boolean;
  count: number;
  /** The names of the pages in it whose count waits for you. */
  waiting: string[];
  buttonRef: RefObject<HTMLButtonElement | null>;
  menuRef: RefObject<HTMLDivElement | null>;
  onDismissOutside: () => void;
  children: ReactNode;
}) {
  const ref = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!open) return;
    const onPointerDown = (e: PointerEvent) => {
      if (!ref.current || ref.current.contains(e.target as Node)) return;
      onDismissOutside();
      setOpen(false);
    };
    const onKeydown = (e: KeyboardEvent) => {
      if (e.key === "Escape") setOpen(false);
    };
    document.addEventListener("pointerdown", onPointerDown);
    document.addEventListener("keydown", onKeydown);
    return () => {
      document.removeEventListener("pointerdown", onPointerDown);
      document.removeEventListener("keydown", onKeydown);
    };
  }, [open, setOpen, onDismissOutside]);

  // Anchored to the chip's right edge, a wide popover would start off a narrow screen's left edge; it moves right
  // to keep the same 12px margin its width cap leaves, also when what it lists widens.
  useLayoutEffect(() => {
    const menu = menuRef.current;
    if (!open || !menu) return;
    const place = () => {
      menu.style.translate = "";
      const left = menu.getBoundingClientRect().left;
      if (left < 12) menu.style.translate = `${12 - left}px 0`;
    };
    place();
    const ro = new ResizeObserver(place);
    ro.observe(menu);
    window.addEventListener("resize", place);
    return () => {
      ro.disconnect();
      window.removeEventListener("resize", place);
    };
  }, [open, menuRef]);

  const label = [`${count} more plugin item${count === 1 ? "" : "s"}`, ...waiting].join("; ");
  return (
    <div ref={ref} data-owns-escape={open ? "open" : undefined} className="relative shrink-0">
      <button
        ref={buttonRef}
        type="button"
        data-testid="topbar-plugin-more"
        onClick={() => setOpen((o) => !o)}
        aria-label={label}
        title={label}
        aria-haspopup="dialog"
        aria-expanded={open}
        // A phone's tap area reaches 44px past the chip, across the row's gap but not onto a neighbour.
        className={`relative w-8 h-8 max-md:after:absolute max-md:after:-inset-x-1.5 max-md:after:-inset-y-2 max-md:after:content-[''] flex items-center justify-center rounded-full font-mono text-[11px] md:text-meta tabular-nums cursor-pointer transition-colors ${
          waiting.length
            ? "bg-surface-900 font-semibold text-status-waiting-badge-text ring-1 ring-inset ring-status-waiting/60 hover:ring-status-waiting"
            : "text-text-secondary bg-surface-700/50 hover:bg-surface-700 hover:text-text-primary"
        }`}
      >
        +{count}
      </button>
      {open && floating && (
        // On a phone the tap that closes the popover lands here, not on the Session under it.
        <div
          aria-hidden
          className="md:hidden fixed inset-0 z-40 pointer-events-auto"
          onClick={() => {
            onDismissOutside();
            setOpen(false);
          }}
        />
      )}
      {open && (
        <div
          ref={menuRef}
          role="dialog"
          aria-label="More plugin items"
          data-testid="topbar-plugin-more-menu"
          // A link chip leaves the page or opens a tab; either way the popover has done its job. It closes after the
          // click: unmounted now, the link would miss its own handler and the browser would load the href itself.
          onClickCapture={(e) => {
            if ((e.target as Element).closest("a")) setTimeout(() => setOpen(false));
          }}
          className={`${MENU} ${MENU_PHONE} absolute right-0 top-full mt-2 z-50 min-w-[180px] max-w-[min(20rem,calc(100vw-1.5rem))] max-h-[calc(100dvh-7rem)] overflow-y-auto overscroll-contain animate-fade-in`}
        >
          {children}
        </div>
      )}
    </div>
  );
}
