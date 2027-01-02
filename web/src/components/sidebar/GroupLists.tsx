import type { ComponentProps, MutableRefObject, ReactNode } from "react";
import { DndContext, MouseSensor, TouchSensor, useSensor, useSensors, type DragEndEvent } from "@dnd-kit/core";
import { SortableContext, verticalListSortingStrategy } from "@dnd-kit/sortable";
import {
  nestedSidebarGroupShouldRender,
  sidebarGroupHasLiveWorkspace,
  sidebarGroupShouldRender,
  UNGROUPED_GROUP_ID,
  type NestedSidebarGroup,
  type SidebarGroup,
  type SidebarWorkspaceView,
} from "../../lib/sidebarGroups";
import { workspaceIsHidden, workspaceIsListed, workspaceIsPinned } from "../../lib/sidebarSort";
import { useSidebarCompact } from "../../lib/sidebarCompact";
import { isSyntheticGroup, SCRATCH_GROUP_ID } from "../../hooks/useRepoGroups";
import { dragEnded, dragStarted, typedClosestCenter, useReleaseDragOnUnmount, type DragClickGuard } from "./dnd";
import { dropTargetAmongSiblings, type ListRow } from "../../lib/sidebarReorder";
import { reportInfo } from "../../lib/toastBus";
import { closeOtherContextMenus } from "../../lib/menuBus";
import { SessionRow } from "./SessionRow";
import { SidebarGroupHeader } from "./SidebarGroupHeader";
import type { SessionTest } from "./filterGroups";
import { ROWS, rowsId } from "./keyboardNav";
import { SortableGroupBlock, SortableSessionRow } from "./Sortable";
import type { DragHandleProps } from "./types";

type RowProps = Omit<ComponentProps<typeof SessionRow>, "indented">;

export interface ListContext {
  hasFilter: boolean;
  readOnly?: boolean;
  offline: boolean;
  displayedActiveId: string | null;
  displayedActiveSessionId: string | null;
  onNew: (prefill?: { group?: string; scratch?: boolean }) => void;
  onCreateSession: (repoPath: string) => void;
  onPinProject?: (repoPath: string) => void;
  onUnpinProject?: (group: SidebarGroup) => void;
  onEditProjectSettings?: (group: SidebarGroup) => void;
  onArchiveGroup: (group: SidebarGroup) => void;
  /** Hides or unhides the Group at `path` in each of `profiles`. */
  onHideGroup: (path: string, profiles: string[], hidden: boolean) => void;
  /** Renames the Group `path` in every profile that has it; resolves to the refusal to show, or null. */
  onRenameGroup?: (path: string, to: string) => Promise<string | null>;
  rowProps: (v: SidebarWorkspaceView) => RowProps;
  /** Which Sessions a header counts, the same test as the filter's result line; every Session when unset. */
  countSession?: SessionTest;
}

const liveViews = (group: SidebarGroup) => group.workspaces.filter((v) => workspaceIsListed(v.workspace));
// A Group slice holds only that Group's sessions, so the workspace id alone would mark every slice.
const containsActive = (views: SidebarWorkspaceView[], id: string | null, sessionId: string | null) =>
  views.some(
    (v) => v.workspace.id === id && (sessionId == null || v.workspace.sessions.some((s) => s.id === sessionId)),
  );

/** Wraps one Group's rows, collapsed or not, so its header's `aria-controls` always resolves. */
function GroupRows({ id, children }: { id: string; children: ReactNode }) {
  return (
    <div id={id} {...{ [ROWS]: "" }}>
      {children}
    </div>
  );
}

/** The profiles an ordinary header hides its Group in: not those where a Group already hides its Sessions. */
const profilesToHide = (group: SidebarGroup) =>
  group.workspaces.flatMap((v) => v.workspace.sessions.filter((s) => s.hidden_group == null).map((s) => s.profile));

/** Header for any group level. `full` is the unfiltered group so "Archive all" covers filtered-out members. A
 *  header with `hiddenIn` heads, in the Hidden section, the Group those profiles hide. */
export function GroupHeader({
  ctx,
  full,
  visible,
  onToggle,
  pinnable = false,
  createsInRepo = false,
  dragHandle,
  rows,
  hiddenIn,
  scope = "",
}: {
  ctx: ListContext;
  full: SidebarGroup;
  visible: SidebarWorkspaceView[];
  hiddenIn?: string[];
  onToggle: () => void;
  pinnable?: boolean;
  createsInRepo?: boolean;
  dragHandle?: DragHandleProps;
  /** Id of the `GroupRows` this header controls. */
  rows: string;
  /** The Repository a nested Group header sits under; empty in Groups. */
  scope?: string;
}) {
  // The compact rail can't fit the name field beside its parent, so Rename waits for the wider sidebar.
  const compact = useSidebarCompact();
  const expanded = ctx.hasFilter || !full.collapsed;
  const locked = ctx.readOnly || ctx.offline;
  const hidden = hiddenIn !== undefined;
  // Rows the Hidden section lists are not an ordinary header's to count or archive.
  const own = (views: SidebarWorkspaceView[]) =>
    hidden ? views : views.filter((v) => !workspaceIsHidden(v.workspace));
  const shown = own(visible);
  const headed = own(full.workspaces);
  const group: SidebarGroup = {
    ...full,
    workspaces: headed,
    status: headed.some((v) => v.workspace.status === "active") ? "active" : "idle",
    collapsed: !expanded,
  };
  const path = full.kind === "sessionGroup" ? full.groupPath : undefined;
  return (
    <SidebarGroupHeader
      group={group}
      rows={shown}
      countSession={ctx.countSession}
      hasActiveChild={!expanded && containsActive(shown, ctx.displayedActiveId, ctx.displayedActiveSessionId)}
      hidden={hidden}
      onToggleHidden={
        locked || !path ? undefined : () => ctx.onHideGroup(path, hiddenIn ?? profilesToHide(full), !hidden)
      }
      onRename={
        locked || compact || !path || hidden || !ctx.onRenameGroup ? undefined : (to) => ctx.onRenameGroup!(path, to)
      }
      scope={scope}
      onClick={() => !ctx.hasFilter && onToggle()}
      onArchiveAll={locked ? undefined : () => ctx.onArchiveGroup(group)}
      onPin={locked || !pinnable ? undefined : ctx.onPinProject}
      onUnpin={locked || !pinnable ? undefined : ctx.onUnpinProject}
      onEditProject={locked || !pinnable ? undefined : ctx.onEditProjectSettings}
      onNewSession={() =>
        full.kind === "repo" && full.id === SCRATCH_GROUP_ID
          ? ctx.onNew({ scratch: true })
          : createsInRepo && full.capabilities.create === "repo" && full.repoPath
            ? ctx.onCreateSession(full.repoPath)
            : full.kind === "sessionGroup" && full.groupPath
              ? ctx.onNew({ group: full.groupPath })
              : ctx.onNew()
      }
      offline={ctx.offline}
      dragHandle={dragHandle}
      rowsId={rows}
    />
  );
}

/** What a drag may do; rows reorder within their own header, headers among themselves. */
export interface DragOptions {
  rowsDisabled: boolean;
  repoHeadersDisabled: boolean;
  groupHeadersDisabled: boolean;
  /** `shown` lists the unpinned rows on screen in the dragged row's list, whose order the drop was made in. */
  onMoveWorkspace: (activeId: string, overId: string, after: boolean, shown?: readonly string[]) => void;
  onMoveRepository: (activeId: string, overId: string, after: boolean) => void;
  /** Moves a Group header among its siblings, by path, under `repoId` when nested in a Repository. */
  onMoveGroup: (activePath: string, overPath: string, after: boolean, repoId?: string) => void;
  dragClickGuard: MutableRefObject<DragClickGuard>;
}

interface SortableData {
  type?: "group" | "sessionGroup" | "workspace";
  workspaceId?: string;
  groupPath?: string;
  repoId?: string;
  parentKey?: string;
  rows?: readonly ListRow[];
  sortable?: { containerId: string | number; index: number };
}

function SidebarDnd({ drag, children }: { drag: DragOptions; children: ReactNode }) {
  useReleaseDragOnUnmount(drag.dragClickGuard);
  // Desktop activates on distance so a still click navigates; touch needs a hold so flicks scroll.
  const sensors = useSensors(
    useSensor(MouseSensor, { activationConstraint: { distance: 8 } }),
    useSensor(TouchSensor, { activationConstraint: { delay: 150, tolerance: 8 } }),
  );
  const handleDragEnd = ({ active, over }: DragEndEvent) => {
    if (!over || active.id === over.id) return;
    const from = active.data.current as SortableData | undefined;
    const to = over.data.current as SortableData | undefined;
    // A row dropped under another header, or a header on a row, is not a move.
    if (!from?.sortable || !to?.sortable || from.sortable.containerId !== to.sortable.containerId) return;
    const after = to.sortable.index > from.sortable.index;
    if (from.type === "group" && !drag.repoHeadersDisabled)
      drag.onMoveRepository(String(active.id), String(over.id), after);
    if (from.type === "sessionGroup" && !drag.groupHeadersDisabled && from.groupPath && to.groupPath) {
      drag.onMoveGroup(from.groupPath, to.groupPath, after, from.repoId);
    }
    if (from.type === "workspace" && !drag.rowsDisabled && from.workspaceId && to.workspaceId) {
      // Nesting puts a child back under its parent wherever the order lists it, so a row moves among its siblings:
      // dropped inside another row's children it goes before or after that whole family, and a child dropped
      // outside its parent's children is refused.
      const rows = from.rows ?? [];
      const target = rows.length ? dropTargetAmongSiblings(rows, String(over.id), from.parentKey) : undefined;
      if (rows.length && !target) {
        reportInfo("A child session moves only among its siblings");
        return;
      }
      // A parent dropped among its own children, or a child among its own, lands where it already is.
      if (target?.workspaceId === from.workspaceId) return;
      // Pinned rows show above the rest whatever their saved place, so they take no part in reading the drop.
      const shown = rows.filter((r) => !r.pinned).map((r) => r.workspaceId);
      drag.onMoveWorkspace(from.workspaceId, target?.workspaceId ?? to.workspaceId, after, shown);
    }
  };
  return (
    <DndContext
      sensors={sensors}
      collisionDetection={typedClosestCenter}
      onDragStart={() => {
        // An open menu would take the Escape that cancels the drag.
        closeOtherContextMenus();
        dragStarted(drag.dragClickGuard.current);
      }}
      onDragEnd={(event) => {
        dragEnded(drag.dragClickGuard.current);
        handleDragEnd(event);
      }}
      onDragCancel={() => dragEnded(drag.dragClickGuard.current)}
    >
      {children}
    </DndContext>
  );
}

/** One header's live rows, each its own drag handle. */
function SortableRows({ ctx, group, drag }: { ctx: ListContext; group: SidebarGroup; drag: DragOptions }) {
  const live = liveViews(group);
  const rows: ListRow[] = live.map((v) => ({
    key: v.key,
    workspaceId: v.workspace.id,
    parentKey: v.parentKey,
    pinned: workspaceIsPinned(v.workspace),
  }));
  return (
    <SortableContext items={live.map((v) => v.key)} strategy={verticalListSortingStrategy}>
      {live.map((v) => (
        <SortableSessionRow
          key={v.key}
          {...ctx.rowProps(v)}
          onCreateSession={ctx.onCreateSession}
          // Pinned rows float to the top of their group, so dragging them is meaningless.
          dragDisabled={drag.rowsDisabled || workspaceIsPinned(v.workspace)}
          depth={v.depth}
          parentKey={v.parentKey}
          rows={rows}
        />
      ))}
    </SortableContext>
  );
}

/** Groups: one header per Group, in the shared sort; headers reorder among their siblings, rows within their
 *  Group. */
export function FlatGroupList({
  ctx,
  groups,
  fullGroups,
  drag,
  onToggleGroup,
}: {
  ctx: ListContext;
  groups: SidebarGroup[];
  fullGroups: SidebarGroup[];
  drag: DragOptions;
  onToggleGroup: (groupId: string) => void;
}) {
  const byId = new Map(fullGroups.map((g) => [g.id, g]));
  const live = groups.filter(sidebarGroupShouldRender);
  const block = (group: SidebarGroup, dragHandle?: DragHandleProps) => (
    <>
      {!group.headerless && (
        <GroupHeader
          ctx={ctx}
          full={{ ...(byId.get(group.id) ?? group), collapsed: group.collapsed }}
          visible={group.workspaces}
          onToggle={() => onToggleGroup(group.id)}
          dragHandle={dragHandle}
          rows={rowsId(group.id)}
        />
      )}
      <GroupRows id={rowsId(group.id)}>
        {(ctx.hasFilter || !group.collapsed) && <SortableRows ctx={ctx} group={group} drag={drag} />}
      </GroupRows>
    </>
  );
  const named = live.filter((g) => g.id !== UNGROUPED_GROUP_ID);
  const off = drag.groupHeadersDisabled;
  // Ungrouped leads, as in the order selection ranges walk.
  return (
    <SidebarDnd drag={drag}>
      {live
        .filter((g) => g.id === UNGROUPED_GROUP_ID)
        .map((group) => (
          <div key={group.id}>{block(group)}</div>
        ))}
      <SortableContext items={named.map((g) => g.id)} strategy={verticalListSortingStrategy}>
        {named.map((group) => (
          <SortableGroupBlock key={group.id} groupId={group.id} groupPath={group.groupPath} disabled={off}>
            {(handle) => block(group, off ? undefined : handle)}
          </SortableGroupBlock>
        ))}
      </SortableContext>
    </SidebarDnd>
  );
}

function IndentedLevel({ testId, repoId, children }: { testId: string; repoId: string; children: ReactNode }) {
  const compact = useSidebarCompact();
  return (
    <div className={compact ? "pl-[4px]" : "pl-3"} data-testid={testId} data-repo-id={repoId}>
      {children}
    </div>
  );
}

/** Repository: a header per repository, its ungrouped rows straight under it, then its Groups. */
export function NestedGroupList({
  ctx,
  groups,
  fullGroups,
  drag,
  onToggleRepo,
  onToggleSubgroup,
}: {
  ctx: ListContext;
  groups: NestedSidebarGroup[];
  fullGroups: NestedSidebarGroup[];
  drag: DragOptions;
  onToggleRepo: (repoId: string) => void;
  onToggleSubgroup: (repoId: string, groupPath: string) => void;
}) {
  const live = groups.filter(nestedSidebarGroupShouldRender);
  const body = ({ repo, subgroups }: NestedSidebarGroup, dragHandle?: DragHandleProps) => {
    const repoRows = rowsId(`repo:${encodeURIComponent(repo.id)}`);
    const fullSubgroups = fullGroups.find((n) => n.repo.id === repo.id)?.subgroups ?? [];
    const shown = subgroups.filter(sidebarGroupHasLiveWorkspace);
    const named = shown.filter((sg) => !sg.headerless);
    // Every id part is encoded, top level included, so `::` is only ever the separator.
    const subgroupId = (sg: SidebarGroup) =>
      `repo:${encodeURIComponent(repo.id)}::${encodeURIComponent(sg.groupPath ?? "")}`;
    return (
      <>
        <GroupHeader
          ctx={ctx}
          // The Groups' slices, not the repository's whole workspaces, so each row keeps its own Sessions.
          full={{
            ...(fullGroups.find((n) => n.repo.id === repo.id)?.repo ?? repo),
            workspaces: fullSubgroups.flatMap((sg) => sg.workspaces),
            collapsed: repo.collapsed,
          }}
          visible={subgroups.flatMap((sg) => sg.workspaces)}
          onToggle={() => onToggleRepo(repo.id)}
          pinnable
          createsInRepo
          dragHandle={dragHandle}
          rows={repoRows}
        />
        <GroupRows id={repoRows}>
          {(ctx.hasFilter || !repo.collapsed) && (
            <>
              {shown
                .filter((sg) => sg.headerless)
                .map((sg) => (
                  <SortableRows key={subgroupId(sg)} ctx={ctx} group={sg} drag={drag} />
                ))}
              <SortableContext items={named.map(subgroupId)} strategy={verticalListSortingStrategy}>
                {named.map((sg) => {
                  const groupPath = sg.groupPath ?? "";
                  const full = fullSubgroups.find((s) => (s.groupPath ?? "") === groupPath) ?? sg;
                  const rows = rowsId(subgroupId(sg));
                  return (
                    <SortableGroupBlock
                      key={subgroupId(sg)}
                      groupId={subgroupId(sg)}
                      groupPath={groupPath}
                      repoId={repo.id}
                      disabled={drag.groupHeadersDisabled}
                    >
                      {(handle) => (
                        <IndentedLevel testId="sidebar-nested-subgroup" repoId={repo.id}>
                          <GroupHeader
                            ctx={ctx}
                            full={{ ...full, collapsed: sg.collapsed }}
                            visible={sg.workspaces}
                            onToggle={() => onToggleSubgroup(repo.id, groupPath)}
                            dragHandle={drag.groupHeadersDisabled ? undefined : handle}
                            rows={rows}
                            scope={repo.id}
                          />
                          <GroupRows id={rows}>
                            {(ctx.hasFilter || !sg.collapsed) && <SortableRows ctx={ctx} group={sg} drag={drag} />}
                          </GroupRows>
                        </IndentedLevel>
                      )}
                    </SortableGroupBlock>
                  );
                })}
              </SortableContext>
            </>
          )}
        </GroupRows>
      </>
    );
  };
  const off = drag.repoHeadersDisabled;
  // Multi-repo and Scratch sort last and do not move, so they are not sortable.
  const sortable = live.filter((n) => !isSyntheticGroup(n.repo.id));
  const repoBlock = (group: NestedSidebarGroup, dragHandle?: DragHandleProps) => (
    <div data-testid="sidebar-nested-repo" data-repo-id={group.repo.id}>
      {body(group, dragHandle)}
    </div>
  );
  return (
    <SidebarDnd drag={drag}>
      <SortableContext items={sortable.map((n) => n.repo.id)} strategy={verticalListSortingStrategy}>
        {sortable.map((group) => (
          <SortableGroupBlock key={group.repo.id} groupId={group.repo.id} disabled={off}>
            {(handle) => repoBlock(group, off ? undefined : handle)}
          </SortableGroupBlock>
        ))}
      </SortableContext>
      {live
        .filter((n) => isSyntheticGroup(n.repo.id))
        .map((group) => (
          <div key={group.repo.id}>{repoBlock(group)}</div>
        ))}
    </SidebarDnd>
  );
}
