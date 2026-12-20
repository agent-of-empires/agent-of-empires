import { FoldChevron } from "../icons";
import { groupDisplayName, type SidebarGroup, type SidebarWorkspaceView } from "../../lib/sidebarGroups";
import { compareNames, workspaceWaitingCount } from "../../lib/sidebarSort";
import { useSidebarCountsShown } from "../../lib/sidebarCounts";
import { useSidebarCompact } from "../../lib/sidebarCompact";
import { GroupHeader, type ListContext } from "./GroupLists";
import { hiddenRows } from "./filterGroups";
import { NAV_ITEM, ROWS, onSidebarArrowKey } from "./keyboardNav";
import { SessionRow } from "./SessionRow";

/** Outside `rowsId`'s "sidebar-rows-" namespace, as the footer's rows are, so no Group can share them. */
const HIDDEN_ROWS = "sidebar-hidden-rows";
const groupRowsId = (path: string) => `${HIDDEN_ROWS}-${encodeURIComponent(path)}`;

function hiddenGroup(path: string, views: SidebarWorkspaceView[], collapsed: boolean): SidebarGroup {
  return {
    id: `hidden:${path}`,
    kind: "sessionGroup",
    displayName: groupDisplayName(path),
    remoteOwnerKey: null,
    workspaces: views,
    status: views.some((v) => v.workspace.status === "active") ? "active" : "idle",
    collapsed,
    capabilities: { create: "generic" },
    groupPath: path,
    registeredProjects: [],
    pinned: false,
    pinnedEmpty: false,
  };
}

/** The folded Hidden section above the footer: a header per hidden Group, those without rows last, then the rows
 *  hidden on their own. */
export function HiddenSection({
  ctx,
  groups,
  fullGroups,
  hiddenGroups,
  expanded,
  onToggle,
  folded,
  onToggleGroup,
}: {
  ctx: ListContext;
  /** The filtered groups, whose hidden rows the section lists. */
  groups: SidebarGroup[];
  /** The unfiltered groups, so a header's menu covers its filtered-out rows. */
  fullGroups: SidebarGroup[];
  /** Each profile's topmost hidden Groups: which profiles a header unhides, and the Groups without rows. */
  hiddenGroups: Record<string, string[]>;
  expanded: boolean;
  onToggle: () => void;
  /** Hidden Groups whose rows are folded under their header. */
  folded: ReadonlySet<string>;
  onToggleGroup: (path: string) => void;
}) {
  const compact = useSidebarCompact();
  const countsShown = useSidebarCountsShown();
  const section = hiddenRows(groups);
  const rows = [...section.groups.flatMap((h) => h.views), ...section.loose];
  const hiddenIn = (path: string) => Object.keys(hiddenGroups).filter((p) => hiddenGroups[p]!.includes(path));
  const withRows = new Set(section.groups.map((h) => h.path));
  // A filter lists only matches, and a Group without rows has none.
  const empty = ctx.hasFilter
    ? []
    : [...new Set(Object.values(hiddenGroups).flat())].filter((path) => !withRows.has(path)).sort(compareNames);
  const headers = [...section.groups, ...empty.map((path) => ({ path, views: [] }))];
  if (rows.length === 0 && headers.length === 0) return null;
  // A filter opens the section, as it opens Group headers, so its matches show.
  const open = expanded || ctx.hasFilter;
  const waiting = rows.reduce((n, v) => n + workspaceWaitingCount(v.workspace), 0);
  const fullByPath = new Map(hiddenRows(fullGroups).groups.map((h) => [h.path, h.views]));
  return (
    <div data-testid="sidebar-hidden-section">
      <button
        onClick={() => !ctx.hasFilter && onToggle()}
        onKeyDown={onSidebarArrowKey}
        data-testid="sidebar-hidden-toggle"
        aria-expanded={open}
        aria-controls={HIDDEN_ROWS}
        {...{ [NAV_ITEM]: "" }}
        className={`w-full flex items-center gap-2 py-1.5 rounded-md md:text-meta font-medium text-text-dim hover:text-text-secondary hover:bg-surface-800/60 cursor-pointer transition-colors border-t border-surface-800/60 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-brand-500 max-md:mt-4 max-md:border-t-0 max-md:text-[12px] max-md:uppercase max-md:tracking-[0.06em] max-md:font-semibold ${
          compact ? "px-2" : "px-3 md:tracking-widest"
        }`}
      >
        <FoldChevron className={`shrink-0 transition-transform duration-75 ${open ? "" : "-rotate-90"}`} />
        {/* Only a folded section counts; the counts do not fit the compact rail. */}
        <span className="truncate">Hidden{compact || open || rows.length === 0 ? "" : ` (${rows.length})`}</span>
        {countsShown && !compact && !open && waiting > 0 && (
          <span className="shrink-0 text-status-waiting" data-testid="sidebar-hidden-waiting">
            · {waiting} waiting
          </span>
        )}
      </button>
      <div id={HIDDEN_ROWS} {...{ [ROWS]: "" }}>
        {open && (
          <>
            {/* One level in, as Repository grouping nests its Groups, so the rows hidden alone after them don't
                read as the last Group's. */}
            <div className="pl-3">
              {headers.map((h) => {
                const id = groupRowsId(h.path);
                const collapsed = folded.has(h.path);
                return (
                  <div key={h.path}>
                    <GroupHeader
                      ctx={ctx}
                      full={hiddenGroup(h.path, fullByPath.get(h.path) ?? h.views, collapsed)}
                      visible={h.views}
                      hiddenIn={hiddenIn(h.path)}
                      onToggle={() => onToggleGroup(h.path)}
                      rows={id}
                    />
                    <div id={id} {...{ [ROWS]: "" }}>
                      {(ctx.hasFilter || !collapsed) &&
                        h.views.map((v) => (
                          <SessionRow key={v.key} {...ctx.rowProps(v)} onCreateSession={ctx.onCreateSession} indented />
                        ))}
                    </div>
                  </div>
                );
              })}
            </div>
            {section.loose.map((v) => (
              <SessionRow key={v.key} {...ctx.rowProps(v)} onCreateSession={ctx.onCreateSession} indented />
            ))}
          </>
        )}
      </div>
    </div>
  );
}
