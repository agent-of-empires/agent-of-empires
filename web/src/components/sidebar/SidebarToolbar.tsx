import type { ReactNode } from "react";
import { House } from "lucide-react";
import type { SidebarGroupBy, SidebarSort } from "../../lib/sidebarView";
import { SidebarViewMenu } from "./SidebarViewMenu";
import type { PluginSortSpec } from "../../lib/pluginUi";

type PluginSortRef = { pluginId: string; entryId: string };

export function SidebarToolbar({
  compact,
  open,
  groupBy,
  onGroupByChange,
  sort,
  onSortChange,
  pluginSorts,
  pluginSortRef,
  onPluginSortChange,
  lockReason,
  onNewGroup,
  newGroupDisabled,
  newGroupLocked,
  filterOpen,
  onToggleFilter,
  phoneMenu,
  onHome,
}: {
  compact: boolean;
  /** False while the desktop sidebar or phone drawer is closed. */
  open: boolean;
  groupBy: SidebarGroupBy;
  onGroupByChange: (groupBy: SidebarGroupBy) => void;
  sort: SidebarSort;
  onSortChange: (sort: SidebarSort) => void;
  pluginSorts: PluginSortSpec[];
  pluginSortRef: PluginSortRef | null;
  onPluginSortChange: (ref: PluginSortRef) => void;
  /** Why this viewer cannot change the shared view: a read-only Daemon or CityHall. */
  lockReason: string | null;
  onNewGroup: () => void;
  newGroupDisabled: boolean;
  newGroupLocked: boolean;
  filterOpen: boolean;
  onToggleFilter: () => void;
  /** The app's ⋯, which a phone's title row carries. */
  phoneMenu?: ReactNode;
  /** A phone's drawer titles itself with a Home button, back to the landing page. */
  onHome?: () => void;
}) {
  return (
    <div
      className={`${compact ? "px-1" : "pl-4 pr-2"} pt-2.5 pb-1.5 max-md:pt-3 max-md:pb-2 max-md:pr-3 max-md:sticky max-md:top-0 max-md:z-10 max-md:bg-surface-950 flex items-center`}
    >
      {compact ? (
        <span className="flex-1" />
      ) : (
        <>
          {/* A phone titles the drawer large, as Claude's app does; wide screens keep a quiet label. */}
          <span
            data-testid="sidebar-axis-heading"
            className={`md:text-meta font-medium text-text-secondary max-md:text-[22px] max-md:font-semibold max-md:text-text-primary flex-1 ${
              onHome ? "max-md:hidden" : ""
            }`}
          >
            Sessions
          </span>
          {onHome && (
            <span className="md:hidden flex-1 flex">
              <button
                type="button"
                onClick={onHome}
                data-testid="sidebar-home"
                className="relative tap-44 h-10 pl-3 pr-4 -ml-1 flex items-center gap-2 rounded-full float-control text-[15px] font-semibold text-text-primary cursor-pointer active:scale-95 transition-transform"
              >
                <House className="size-[18px]" strokeWidth={1.75} aria-hidden />
                Home
              </button>
            </span>
          )}
          <SidebarViewMenu
            sidebarOpen={open}
            groupBy={groupBy}
            onGroupByChange={onGroupByChange}
            sort={sort}
            onSortChange={onSortChange}
            pluginSorts={pluginSorts}
            pluginSortRef={pluginSortRef}
            onPluginSortChange={onPluginSortChange}
            lockReason={lockReason}
            onNewGroup={onNewGroup}
            newGroupDisabled={newGroupDisabled}
            newGroupLocked={newGroupLocked}
            filterOpen={filterOpen}
            onToggleFilter={onToggleFilter}
          />
          {phoneMenu && <div className="md:hidden ml-2">{phoneMenu}</div>}
        </>
      )}
    </div>
  );
}
