import { useId, useRef, useState } from "react";
import { SlidersHorizontal } from "lucide-react";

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
import { useFitInList } from "./useFitInList";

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

/** The sidebar's one view control, as Claude Code desktop keeps a single icon by its list: the grouping and sort
 *  every Client shares, this browser's plugin sorts, and whether the filter bar shows. Its name says the view. */
export function SidebarViewMenu({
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
  onAddProject,
  filterOpen,
  onToggleFilter,
}: {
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
  /** Omitted while this dashboard can't register a Project. */
  onAddProject?: () => void;
  filterOpen: boolean;
  onToggleFilter: () => void;
}) {
  const [open, setOpen] = useState(false);
  const reasonId = useId();
  const triggerRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  useFitInList(menuRef, open);
  useOutsideDismiss(open, [triggerRef, menuRef], (e) => {
    setOpen(false);
    if (e.type === "keydown") triggerRef.current?.focus();
  });
  // A stale ref (for example after a daemon restart) falls back to the built-in sort.
  const activePlugin = pluginSortRef
    ? pluginSorts.find((s) => s.pluginId === pluginSortRef.pluginId && s.entryId === pluginSortRef.entryId)
    : undefined;
  const name = listOptionsLabel(groupBy, sort, activePlugin?.label);
  const choose = (restoreFocus: boolean, fn: () => void) => {
    setOpen(false);
    if (restoreFocus) triggerRef.current?.focus();
    fn();
  };
  return (
    <div className="relative">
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
      {open && (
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
          className="absolute right-0 top-full mt-1 z-50 w-60"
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
          {onAddProject && (
            <MenuItem
              role="menuitem"
              tabIndex={-1}
              // The dialog returns focus to the trigger, not to this removed item.
              onClick={() => choose(true, onAddProject)}
            >
            // The trigger takes focus from a pointer too: this item is gone when the form closes.
            <MenuItem role="menuitem" tabIndex={-1} onClick={() => choose(true, onAddProject)}>
              + Add project…
            </MenuItem>
          )}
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
                    choose(k, () => !checked && onPluginSortChange({ pluginId: spec.pluginId, entryId: spec.entryId }))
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
        </DropdownMenu>
      )}
    </div>
  );
}
