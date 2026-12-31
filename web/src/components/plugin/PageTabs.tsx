import {
  useLayoutEffect,
  useRef,
  useState,
  type ComponentPropsWithRef,
  type KeyboardEvent,
  type ReactNode,
  type RefObject,
} from "react";
import {
  DndContext,
  MouseSensor,
  TouchSensor,
  closestCenter,
  useDndContext,
  useSensor,
  useSensors,
  type CollisionDetection,
  type Modifier,
} from "@dnd-kit/core";
import { SortableContext, useSortable, type SortingStrategy } from "@dnd-kit/sortable";

import { countText } from "../../lib/countText";
import type { PageTab, PageTabs as PageTabList } from "../../lib/pluginBridge";
import { reorderTabs } from "../../lib/reorderTabs";
import { fitTabs, type TabWidth } from "../../lib/tabFit";
import { DropdownMenu, MenuItem } from "../ContextMenu";
import { moveMenuFocus } from "../menuFocus";
import { PluginIdentityIcon } from "../settings/PluginIdentityIcon";
import { dragEnded, dragStarted, newDragClickGuard, useSuppressClickAfterDrag } from "../sidebar/dnd";
import { useOutsideDismiss } from "../useOutsideDismiss";

// The gaps `faceClass` and the bar draw: inside a tab, and between tabs.
const GAPS = { wide: { face: 6, tab: 4 }, phone: { face: 4, tab: 0 } };
const PHONE_TAB_W = 44;
const MENU_W = 240;
const MENU_MARGIN = 12;

const COUNT = "shrink-0 font-mono text-[11px] md:text-meta tabular-nums text-text-dim";

/** A phone's title pill, as TopBar draws a sidebar page's heading. */
const PILL = "rounded-full float-control";

const faceClass = (compact: boolean) =>
  `flex items-center justify-center px-2 text-[13px] md:text-body font-medium ${
    compact ? "h-11 -my-px min-w-11 gap-1 rounded-full" : "h-8 gap-1.5 rounded-md"
  }`;

/** A tab's count and mark, nothing without either. */
function Extras({ tab: { count, mark } }: { tab: PageTab }) {
  return (
    <>
      {!!count && <span className={COUNT}>{countText(count)}</span>}
      {mark && (
        <PluginIdentityIcon
          icon={mark.icon}
          className={`size-3.5 ${mark.tone === "warning" ? "text-status-warning" : "text-text-dim"}`}
        />
      )}
    </>
  );
}

function Face({ tab, titled, titleClass }: { tab: PageTab; titled: boolean; titleClass: string }) {
  return (
    <>
      {tab.icon && <PluginIdentityIcon icon={tab.icon} />}
      {titled && (
        <span data-tab-title="" className={`min-w-0 truncate ${titleClass}`}>
          {tab.title}
        </span>
      )}
      <Extras tab={tab} />
    </>
  );
}

const alongBar: Modifier = ({ transform }) => ({ ...transform, y: 0 });

/** The other tabs are drop targets too, or dnd-kit would not measure them. */
const closestMovable: CollisionDetection = (args) =>
  closestCenter({
    ...args,
    droppableContainers: args.droppableContainers.filter((c) => c.data.current?.movable),
  });

/** A tab in the bar. A movable one is its own handle, as a sidebar row is. */
function BarTab({
  id,
  movable,
  tabRef,
  className,
  ...props
}: ComponentPropsWithRef<"button"> & { id: string; movable: boolean; tabRef: (el: HTMLButtonElement | null) => void }) {
  const { listeners, setNodeRef, transform, transition, isDragging } = useSortable({
    id,
    disabled: { draggable: !movable },
    data: { movable },
  });
  return (
    <button
      data-tab={id}
      ref={(el) => {
        setNodeRef(el);
        tabRef(el);
      }}
      type="button"
      role="tab"
      {...listeners}
      {...props}
      style={
        transform
          ? { transform: `translateX(${transform.x}px)`, transition, zIndex: isDragging ? 10 : undefined }
          : undefined
      }
      className={`${className} ${isDragging ? "relative bg-surface-800 ring-2 ring-inset ring-brand-500 shadow-lg" : ""}`}
    />
  );
}

/** Draws the bar during a drag as the drop will leave it. */
const asDropped =
  (tabs: PageTab[], gap: number): SortingStrategy =>
  ({ rects, activeIndex, overIndex, index }) => {
    let left = rects[0]?.left ?? 0;
    for (const tab of reorderTabs(tabs, activeIndex, overIndex)) {
      const rect = rects[tabs.indexOf(tab)];
      if (!rect) return null;
      if (tab === tabs[index]) return { x: left - rect.left, y: 0, scaleX: 1, scaleY: 1 };
      left += rect.width + gap;
    }
    return null;
  };

/** Over the page's frame, which would otherwise keep the pointer to itself. Its release picks no tab, not even
 *  after Escape. */
function DragCover() {
  const dragging = useDndContext().active !== null;
  const clicks = useRef(newDragClickGuard());
  useSuppressClickAfterDrag(clicks);
  // Here and not in the context's events: the page can take the bar away during a drag, which fires none.
  useLayoutEffect(() => {
    const guard = clicks.current;
    if (!dragging) return;
    dragStarted(guard);
    return () => {
      dragEnded(guard);
      // A release over the page's frame never reaches dnd-kit's sensor, which cancels on this event.
      window.dispatchEvent(new Event("visibilitychange"));
    };
  }, [dragging]);
  return dragging && <div aria-hidden="true" className="fixed inset-0 z-40 cursor-grabbing pointer-events-auto" />;
}

function MoreFace({ tabs }: { tabs: PageTab[] }) {
  const count = tabs.reduce((sum, t) => sum + (t.count ?? 0), 0);
  return (
    <>
      <span className="shrink-0 tabular-nums">+{tabs.length}</span>
      {count > 0 && <span className={COUNT}>{countText(count)}</span>}
    </>
  );
}

/** The tabs a plugin page asked for, in place of its title. What does not fit loses its title, then moves into a
 *  "+N" menu. `compact` is a phone's pill. */
export function PageTabs({
  pageTitle,
  list: { tabs, selected },
  onPick,
  onMove,
  compact,
  focusedRef,
}: {
  pageTitle: string;
  list: PageTabList;
  onPick: (id: string) => void;
  /** A drag put the tab in the place of the tab `to`. */
  onMove: (id: string, to: string) => void;
  compact: boolean;
  /** The tab whose control has focus, "" for the "+N" button. The caller keeps it, so it outlives a move of the bar. */
  focusedRef: RefObject<string | null>;
}) {
  const gaps = compact ? GAPS.phone : GAPS.wide;
  const outerRef = useRef<HTMLDivElement>(null);
  const measureRef = useRef<HTMLDivElement>(null);
  const tabRefs = useRef(new Map<string, HTMLButtonElement>());
  const moreRef = useRef<HTMLButtonElement>(null);
  // As the sidebar's rows: a finger that rests picks the tab up, one that moves at once is a swipe.
  const sensors = useSensors(
    useSensor(MouseSensor, { activationConstraint: { distance: 8 } }),
    useSensor(TouchSensor, { activationConstraint: { delay: 150, tolerance: 8 } }),
  );
  // The picked tab takes focus once it is in the bar, which a pick from the menu puts it in.
  const focusId = useRef<string | null>(null);
  const [size, setSize] = useState({ avail: Infinity, more: 0, menu: 0, widths: [] as TabWidth[] });

  const heading = tabs.length === 1 && !tabs[0]!.iconOnly;
  const titleClass = heading ? "max-w-80" : compact ? "max-w-36" : "max-w-48";
  // A phone keeps icon-only tabs in the menu, except the open one.
  const inBar = compact ? tabs.filter((t) => !t.iconOnly || t.id === selected) : tabs;

  useLayoutEffect(() => {
    const outer = outerRef.current;
    const copies = measureRef.current;
    if (!outer || !copies) return;
    const measure = () => {
      const all = [...copies.children].map((el) => {
        const full = el.getBoundingClientRect().width;
        const title = el.querySelector("[data-tab-title]")?.getBoundingClientRect().width;
        const add = title === undefined ? 0 : title + gaps.face;
        const short = Math.max(full - add, compact ? PHONE_TAB_W : 0);
        return { short, title: full - short };
      });
      const menu = all.pop()?.short ?? 0;
      const more = all.pop()?.short ?? 0;
      const { width } = outer.getBoundingClientRect();
      // A phone's pill has a 1px edge on each side. Without layout there is nothing to fit.
      const avail = width > 0 ? width - (compact ? 2 : 0) : Infinity;
      const next = { avail, more, menu, widths: all };
      setSize((s) => (JSON.stringify(s) === JSON.stringify(next) ? s : next));
    };
    measure();
    const ro = new ResizeObserver(measure);
    ro.observe(outer);
    ro.observe(copies);
    return () => ro.disconnect();
  }, [tabs, compact, gaps]);

  const hidesTitle = (t: PageTab) => !!t.icon && !!t.iconOnly && !compact;
  const at = inBar.findIndex((t) => t.id === selected);
  const none: TabWidth = { short: 0, title: 0 };
  const fit = fitTabs(
    inBar.map((t) => {
      const w = size.widths[tabs.indexOf(t)] ?? none;
      if (hidesTitle(t)) return { short: w.short, title: 0 };
      return t.icon ? w : { short: w.short + w.title, title: 0 };
    }),
    at,
    size.avail,
    {
      gap: gaps.tab,
      more: size.more,
      titles: !compact || inBar.length <= 2,
      menu: inBar.length < tabs.length ? size.menu : 0,
    },
  );
  const shown = inBar.filter((_, i) => fit.shown.has(i));
  const hidden = tabs.filter((t) => !shown.includes(t));
  const canMove = shown.filter((t) => t.movable).length > 1;
  const stop = shown.some((t) => t.id === selected) ? selected : shown[0]?.id;

  useLayoutEffect(() => {
    // React reports no blur for a focused control it removed, so `focusedRef` still names that one's tab.
    const lost = document.activeElement === document.body ? focusedRef.current : null;
    const id = focusId.current ?? lost;
    focusId.current = null;
    // A tab that is not in the bar is behind the "+N" button.
    if (id !== null) (tabRefs.current.get(id) ?? moreRef.current ?? tabRefs.current.get(stop ?? ""))?.focus();
  });
  useLayoutEffect(
    () => () =>
      // A moved bar mounts again at once and takes the focus. One the page asks for later must not.
      queueMicrotask(() => {
        if (document.activeElement === document.body) focusedRef.current = null;
      }),
    [focusedRef],
  );

  const pick = (id: string) => {
    focusId.current = id;
    onPick(id);
  };
  const onKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    if (e.metaKey || e.ctrlKey || e.altKey || e.shiftKey) return;
    const from = shown.findIndex((t) => tabRefs.current.get(t.id) === document.activeElement);
    const to = { ArrowLeft: from - 1, ArrowRight: from + 1, Home: 0, End: shown.length - 1 }[e.key];
    if (to === undefined) return;
    e.preventDefault();
    pick(shown[(to + shown.length) % shown.length]!.id);
  };

  let bar: ReactNode;
  if (heading) {
    const tab = tabs[0]!;
    bar = (
      <h1
        title={tab.label || tab.title}
        aria-label={tab.label || undefined}
        className={`min-w-0 text-text-primary ${faceClass(compact)} ${compact ? PILL : ""}`}
      >
        <Face tab={tab} titled titleClass={titleClass} />
      </h1>
    );
  } else {
    bar = (
      <DndContext
        sensors={sensors}
        modifiers={[alongBar]}
        collisionDetection={closestMovable}
        onDragEnd={({ active, over }) => {
          if (over && over.id !== active.id) onMove(String(active.id), String(over.id));
        }}
      >
        <div className={`min-w-0 flex items-center ${compact ? `h-11 ${PILL}` : "gap-1"}`}>
          <div
            role="tablist"
            aria-label={pageTitle}
            onKeyDown={onKeyDown}
            className={`min-w-0 flex items-center ${compact ? "" : "gap-1"}`}
          >
            <SortableContext items={shown.map((t) => t.id)} strategy={asDropped(shown, gaps.tab)}>
              {shown.map((tab) => {
                const current = tab.id === selected;
                return (
                  <BarTab
                    key={tab.id}
                    id={tab.id}
                    movable={canMove && !!tab.movable}
                    tabRef={(el) => {
                      if (el) tabRefs.current.set(tab.id, el);
                      else tabRefs.current.delete(tab.id);
                    }}
                    aria-selected={current}
                    aria-label={tab.label || tab.title}
                    title={tab.label || tab.title}
                    tabIndex={tab.id === stop ? 0 : -1}
                    onClick={() => pick(tab.id)}
                    className={`cursor-pointer transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-brand-500 ${faceClass(compact)} ${
                      current ? "min-w-0 text-text-primary" : "shrink-0 text-text-dim hover:text-text-secondary"
                    }`}
                  >
                    <Face
                      tab={tab}
                      titled={!tab.icon || (!hidesTitle(tab) && (current || fit.titles))}
                      titleClass={titleClass}
                    />
                  </BarTab>
                );
              })}
            </SortableContext>
          </div>
          {hidden.length > 0 && <MoreTabs buttonRef={moreRef} tabs={hidden} onPick={pick} compact={compact} />}
        </div>
        <DragCover />
      </DndContext>
    );
  }

  return (
    <div
      ref={outerRef}
      data-page-tabs=""
      onFocus={(e) => {
        focusedRef.current = e.target.closest<HTMLElement>("[data-tab]")?.dataset.tab ?? "";
      }}
      onBlur={(e) => {
        // At the phone breakpoint CSS hides the bar, which blurs it, before the next one is drawn.
        if (e.target.checkVisibility?.() !== false) focusedRef.current = null;
      }}
      className={`relative flex-1 min-w-0 flex ${compact ? "md:hidden in-[header]:justify-center group-has-[[data-live-slow-notice]]/center:hidden" : ""}`}
    >
      {bar}
      {/* Every tab at its full width, to measure; zero-sized so it takes no room and cannot scroll. */}
      <div aria-hidden="true" className="absolute size-0 overflow-hidden invisible">
        <div ref={measureRef} className="flex w-max">
          {tabs.map((tab) => (
            <span key={tab.id} className={`shrink-0 ${faceClass(compact)}`}>
              <Face tab={tab} titled titleClass={titleClass} />
            </span>
          ))}
          {/* The "+N" at its widest, then with only the tabs that are always in its menu. */}
          {[tabs, tabs.filter((t) => !inBar.includes(t))].map((behind, i) => (
            <span key={i} className={`shrink-0 ${faceClass(compact)}`}>
              <MoreFace tabs={behind} />
            </span>
          ))}
        </div>
      </div>
    </div>
  );
}

function MoreTabs({
  buttonRef,
  tabs,
  onPick,
  compact,
}: {
  buttonRef: RefObject<HTMLButtonElement | null>;
  tabs: PageTab[];
  onPick: (id: string) => void;
  compact: boolean;
}) {
  const menuRef = useRef<HTMLDivElement>(null);
  // Where the open menu starts, from the button's left edge.
  const [left, setLeft] = useState<number | null>(null);
  const open = left !== null;
  useOutsideDismiss(open, [buttonRef, menuRef], (e) => {
    setLeft(null);
    if (e.type === "keydown") buttonRef.current?.focus();
  });
  const count = tabs.reduce((sum, t) => sum + (t.count ?? 0), 0);
  const label = `${tabs.length} more tab${tabs.length === 1 ? "" : "s"}${count > 0 ? `, ${countText(count)}` : ""}`;

  return (
    <div className="relative shrink-0">
      <button
        ref={buttonRef}
        type="button"
        aria-haspopup="menu"
        aria-expanded={open}
        aria-label={label}
        title={label}
        onClick={(e) => {
          const x = e.currentTarget.getBoundingClientRect().left;
          setLeft(open ? null : Math.max(MENU_MARGIN, Math.min(x, window.innerWidth - MENU_W - MENU_MARGIN)) - x);
        }}
        className={`cursor-pointer transition-colors text-text-dim hover:text-text-secondary focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-brand-500 ${faceClass(compact)}`}
      >
        <MoreFace tabs={tabs} />
      </button>
      {open && (
        <>
          {/* Over the page's frame, which would otherwise keep a click outside the menu to itself. */}
          <div aria-hidden="true" className="fixed inset-0 z-40 pointer-events-auto" onClick={() => setLeft(null)} />
          <DropdownMenu
            menuRef={menuRef}
            label={label}
            initialFocus="first"
            onKeyDown={(e) => {
              if (e.key !== "Tab") return moveMenuFocus(e);
              // The browser then moves on from the button, past the menu's items.
              buttonRef.current?.focus();
              setLeft(null);
            }}
            style={{ left, width: MENU_W }}
            className="absolute top-full mt-2 z-50 max-h-[calc(100dvh-7rem)]"
          >
            {tabs.map((tab) => (
              <div key={tab.id} role="none" data-tab={tab.id}>
                <MenuItem
                  role="menuitem"
                  ariaLabel={tab.label || undefined}
                  icon={tab.icon && <PluginIdentityIcon icon={tab.icon} />}
                  trailing={
                    (!!tab.count || tab.mark) && (
                      <span className="flex items-center gap-1.5">
                        <Extras tab={tab} />
                      </span>
                    )
                  }
                  onClick={() => {
                    setLeft(null);
                    onPick(tab.id);
                  }}
                >
                  {tab.title}
                </MenuItem>
              </div>
            ))}
          </DropdownMenu>
        </>
      )}
    </div>
  );
}
