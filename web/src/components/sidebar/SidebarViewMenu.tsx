import { useId, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { SlidersHorizontal } from "lucide-react";

import { clampMenuPosition } from "../../lib/menuPosition";
import type { PluginSortSpec } from "../../lib/pluginUi";
import {
  GROUP_BY_LABEL,
  listOptionsLabel,
  SORT_LABEL,
  type SidebarGroupBy,
  type SidebarSort,
} from "../../lib/sidebarView";
import { DropdownMenu, MenuHeading, MenuItem, MenuSeparator } from "../ContextMenu";
import { moveMenuFocus } from "../menuFocus";
import { Tooltip } from "../Tooltip";
import { useOutsideDismiss } from "../useOutsideDismiss";
import { TOOLBAR_BUTTON, TOOLBAR_TINT } from "./styles";
import { SHORT_PX } from "./useFitInList";

type PluginSortRef = { pluginId: string; entryId: string };

const OPEN_TINT = "text-text-primary bg-surface-700/60";
const GROUPINGS: readonly SidebarGroupBy[] = ["project", "group"];
const SORTS: readonly SidebarSort[] = ["custom", "newest", "last_activity", "name"];

function Option({
  role,
  checked,
  testId,
  label,
  hint,
  disabledBy,
  onSelect,
}: {
  role: "menuitemradio" | "menuitemcheckbox";
  checked: boolean;
  testId: string;
  label: string;
  hint?: string;
  disabledBy?: string;
  /** `keyboard` when Enter or Space picked it, not a pointer. */
  onSelect: (keyboard: boolean) => void;
}) {
  return (
    <MenuItem
      role={role}
      checked={checked}
      disabledBy={disabledBy}
      tabIndex={-1}
      testId={testId}
      // A keyboard click carries no pointer detail.
      onClick={(e) => onSelect(e.detail === 0)}
    >
      {label}
      {hint && <span className="text-text-secondary"> · {hint}</span>}
    </MenuItem>
  );
}

/** Whether CSS removed the element from layout, itself or through an ancestor. An empty box alone does not tell: jsdom has no
 *  layout, and older Safari has no `checkVisibility`. */
function isDisplayNone(element: Element): boolean {
  for (let el: Element | null = element; el; el = el.parentElement) {
    if (getComputedStyle(el).display === "none") return true;
  }
  return false;
}

/** The sidebar's one view control, as Claude Code desktop keeps a single icon by its list: the grouping and sort
 *  every Client shares, this browser's plugin sorts, and whether the filter bar shows. Its name says the view. */
export function SidebarViewMenu({
  sidebarOpen = true,
  groupBy,
  onGroupByChange,
  sort,
  onSortChange,
  pluginSorts,
  pluginSortRef,
  onPluginSortChange,
  lockReason = null,
  onNewGroup,
  newGroupDisabled = false,
  newGroupLocked = false,
  filterOpen,
  onToggleFilter,
}: {
  /** False while the sidebar or phone drawer is closed; closes the portalled menu with it. */
  sidebarOpen?: boolean;
  groupBy: SidebarGroupBy;
  onGroupByChange: (groupBy: SidebarGroupBy) => void;
  sort: SidebarSort;
  onSortChange: (sort: SidebarSort) => void;
  pluginSorts: PluginSortSpec[];
  pluginSortRef: PluginSortRef | null;
  onPluginSortChange: (ref: PluginSortRef) => void;
  /** Why this viewer cannot change the shared view, which is the Daemon's: a read-only Daemon or CityHall. */
  lockReason?: string | null;
  /** Opens New group, which asks for a name and the Sessions to put in it. */
  onNewGroup: () => void;
  /** Unavailable while offline, so it says nothing. */
  newGroupDisabled?: boolean;
  /** Refused by a read-only Daemon: reachable and described by the lock reason, like the choices. */
  newGroupLocked?: boolean;
  filterOpen: boolean;
  onToggleFilter: () => void;
}) {
  const [open, setOpen] = useState(false);
  // Closing the desktop sidebar or phone drawer leaves this mounted; focus mode, full-page views and the compact rail unmount it.
  if (!sidebarOpen && open) setOpen(false);
  const reasonId = useId();
  const triggerRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const anchorRef = useRef<HTMLDivElement>(null);
  const [pos, setPos] = useState<{ left: number; top: number; maxHeight: number } | null>(null);
  // Portalled and fixed, so the sidebar's scroll box and stacking context cannot clip it, and clamped to the window:
  // 15rem can outgrow a narrow sidebar or a small viewport with enlarged text. Tracked every frame while open so it
  // follows the trigger through a scroll, a resize or a banner above. It ends above the window's bottom edge and a phone's
  // keyboard; with less than SHORT_PX below the trigger, it slides up over it.
  useLayoutEffect(() => {
    const menu = menuRef.current;
    const anchor = anchorRef.current;
    if (!open || !menu || !anchor) return;
    let frame = 0;
    const place = () => {
      const a = anchor.getBoundingClientRect();
      if (a.width === 0 && isDisplayNone(anchor)) {
        setOpen(false);
        return;
      }
      const viewport = window.visualViewport;
      const bottom = viewport ? Math.min(window.innerHeight, viewport.offsetTop + viewport.height) : window.innerHeight;
      const { width, height } = menu.getBoundingClientRect();
      const { x } = clampMenuPosition({
        x: a.right - width,
        y: a.bottom,
        menuWidth: width,
        menuHeight: height,
        viewportWidth: window.innerWidth,
        viewportHeight: bottom,
      });
      const top = Math.min(a.bottom + 4, Math.max(8, bottom - SHORT_PX - 8));
      const maxHeight = Math.max(0, bottom - top - 8);
      setPos((p) => (p?.left === x && p.top === top && p.maxHeight === maxHeight ? p : { left: x, top, maxHeight }));
      frame = requestAnimationFrame(place);
    };
    place();
    return () => cancelAnimationFrame(frame);
  }, [open]);
  useOutsideDismiss(open, [triggerRef, menuRef], (e) => {
    setOpen(false);
    if (e.type === "keydown") triggerRef.current?.focus();
  });
  // A stale ref (for example after a daemon restart) falls back to the built-in sort.
  const activePlugin = pluginSortRef
    ? pluginSorts.find((s) => s.pluginId === pluginSortRef.pluginId && s.entryId === pluginSortRef.entryId)
    : undefined;
  const name = listOptionsLabel(groupBy, sort, activePlugin?.label);
  // A keyboard choice hands focus back to the trigger, where a pointer's would only raise its tooltip; a
  // choice that opens the filter then moves it there.
  const choose = (keyboard: boolean, fn: () => void) => {
    setOpen(false);
    if (keyboard) triggerRef.current?.focus();
    fn();
  };
  return (
    <div ref={anchorRef} className="relative">
      <Tooltip text={name} multiline open={open ? false : undefined}>
        <button
          ref={triggerRef}
          type="button"
          onClick={() => setOpen((o) => !o)}
          aria-haspopup="menu"
          aria-expanded={open}
          aria-label={name}
          data-testid="sidebar-view-toggle"
          data-group-by={groupBy}
          data-sort={activePlugin ? "plugin" : sort}
          // Neutral when open: amber stays for Needs you and the selection. A phone shows it as a round button
          // beside the title, as Claude's app does.
          className={`${TOOLBAR_BUTTON} ${TOOLBAR_TINT(open, OPEN_TINT)} max-md:relative max-md:w-10 max-md:h-10 max-md:rounded-full max-md:float-control max-md:tap-44`}
        >
          <SlidersHorizontal className="size-3.5" aria-hidden />
        </button>
      </Tooltip>
      {open &&
        createPortal(
          <DropdownMenu
            menuRef={menuRef}
            initialFocus="checked"
            label="List options"
            describedBy={lockReason ? reasonId : undefined}
            testId="sidebar-view-menu"
            onKeyDown={(e) => {
              // Tab leaves the menu rather than walking its options.
              if (e.key === "Tab") {
                e.preventDefault();
                setOpen(false);
                triggerRef.current?.focus();
                return;
              }
              moveMenuFocus(e);
            }}
            // Under z-50 dialogs such as Help, above the sidebar and phone drawer card.
            className="fixed z-40 w-60 max-w-[calc(100vw-16px)]"
            style={pos ?? undefined}
          >
            {lockReason && (
              <div
                id={reasonId}
                className="px-3 pt-1 pb-1.5 text-[12px] md:text-meta text-text-muted"
                data-testid="sidebar-view-lock-reason"
              >
                {lockReason}
              </div>
            )}
            <MenuHeading decorative>Group by</MenuHeading>
            <div role="group" aria-label="Group by">
              {GROUPINGS.map((value) => (
                <Option
                  key={value}
                  role="menuitemradio"
                  checked={value === groupBy}
                  testId={`sidebar-view-group-${value}`}
                  label={GROUP_BY_LABEL[value]}
                  disabledBy={lockReason ? reasonId : undefined}
                  onSelect={(k) => choose(k, () => value !== groupBy && onGroupByChange(value))}
                />
              ))}
            </div>
            {/* Under Group by, past a divider, so it does not read as a third grouping. */}
            <MenuSeparator />
            <MenuItem
              role="menuitem"
              tabIndex={-1}
              testId="sidebar-view-new-group"
              disabled={newGroupDisabled && !(newGroupLocked && lockReason)}
              disabledBy={newGroupLocked && lockReason ? reasonId : undefined}
              // From the keyboard the trigger takes focus first, so the dialog hands it back there on close.
              onClick={(e) => choose(e.detail === 0, onNewGroup)}
            >
              + New group…
            </MenuItem>
            <MenuSeparator />
            <MenuHeading decorative>Sort by</MenuHeading>
            <div role="group" aria-label="Sort by">
              {SORTS.map((value) => (
                <Option
                  key={value}
                  role="menuitemradio"
                  checked={!activePlugin && value === sort}
                  testId={`sidebar-view-sort-${value}`}
                  label={SORT_LABEL[value]}
                  hint={value === "custom" ? "drag to reorder" : undefined}
                  // Picking the shared sort back only drops this browser's plugin sort, which writes nothing.
                  disabledBy={lockReason && !(activePlugin && value === sort) ? reasonId : undefined}
                  onSelect={(k) => choose(k, () => (activePlugin || value !== sort) && onSortChange(value))}
                />
              ))}
              {pluginSorts.map((spec) => {
                const checked = activePlugin?.pluginId === spec.pluginId && activePlugin.entryId === spec.entryId;
                return (
                  <Option
                    key={`${spec.pluginId}:${spec.entryId}`}
                    role="menuitemradio"
                    checked={checked}
                    testId={`sidebar-sort-option-plugin-${spec.entryId}`}
                    label={spec.label}
                    hint="this browser"
                    onSelect={(k) =>
                      choose(
                        k,
                        () => !checked && onPluginSortChange({ pluginId: spec.pluginId, entryId: spec.entryId }),
                      )
                    }
                  />
                );
              })}
            </div>
            <MenuSeparator />
            <Option
              role="menuitemcheckbox"
              checked={filterOpen}
              testId="sidebar-filter-toggle"
              label="Show filter bar"
              onSelect={(k) => choose(k, onToggleFilter)}
            />
          </DropdownMenu>,
          document.body,
        )}
    </div>
  );
}
