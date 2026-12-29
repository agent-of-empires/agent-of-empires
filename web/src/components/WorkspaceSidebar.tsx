import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { usePluginAttention, usePluginUiEntries } from "../lib/pluginUiContext";
import { pluginSortSpecs } from "../lib/pluginUi";
import type { ProjectInfo, RepoGroup, Workspace } from "../lib/types";
import type { WizardPrefill } from "./session-wizard/SessionWizard";
import type { SessionMutation } from "../lib/api";
import type { TrashRecoveryTarget } from "../lib/trashActions";
import { SidebarSystemHealth } from "./SystemHealthStrip";
import type { SidebarGroupBy, SidebarSort } from "../lib/sidebarView";
import {
  archivableSessions,
  type NestedSidebarGroup,
  type SidebarGroup,
  type SidebarWorkspaceView,
} from "../lib/sidebarGroups";
import { useWebSettings } from "../hooks/useWebSettings";
import { SidebarCompactContext } from "../lib/sidebarCompact";
import { useMediaQuery } from "../hooks/useMediaQuery";
import { useServerDown } from "../lib/connectionState";
import { sessionNeedsYou } from "../lib/sidebarSort";
import { useUnreadIndicatorEnabled } from "../lib/unreadIndicator";
import { useSidebarTriage } from "../hooks/useSidebarTriage";
import { sessionWorkspaces } from "../lib/sessionWorkspace";
import { ProjectsSection } from "./ProjectsSection";
import { FoldChevron, PlusIcon, StrokeIcon } from "./icons";
import { OverflowMenu, type OverflowItem } from "./OverflowMenu";
import { Plus, Search, X } from "lucide-react";
import { usePersistedFlag } from "./usePersistedFlag";
import { NAV_ITEM, ROWS, onSidebarArrowKey } from "./sidebar/keyboardNav";
import { newDragClickGuard, useSuppressClickAfterDrag, type DragClickGuard } from "./sidebar/dnd";
import {
  filterFlat,
  filterNested,
  makeRowFilter,
  noMatchSentence,
  renderedOrder,
  sessionPassesAll,
  shownSessionCount,
  sunkViews,
  visibleSubgroups,
  type SessionTest,
} from "./sidebar/filterGroups";
import { FlatGroupList, NestedGroupList, type DragOptions, type ListContext } from "./sidebar/GroupLists";
import { HiddenSection } from "./sidebar/HiddenSection";
import { settleRenameHandoff } from "./sidebar/renameHandoff";
import { SessionRow } from "./sidebar/SessionRow";
import { SidebarSuggestions } from "./sidebar/SidebarSuggestions";
import { SidebarToolbar } from "./sidebar/SidebarToolbar";
import { FilterMenu } from "./sidebar/FilterMenu";
import { FilterChips } from "./sidebar/FilterChips";
import { useMenuFilters } from "./sidebar/useMenuFilters";
import { loadFilterBar, saveFilterBar } from "./sidebar/savedFilterBar";
import { SidebarNav } from "./sidebar/SidebarNav";
import { PluginPageDrawerRows } from "./plugin/PluginPageButtons";
import { NewGroupDialog } from "./sidebar/NewGroupDialog";
import {
  continuation,
  inProfiles,
  profilesUnder,
  renameGroupInProfiles,
  type GroupFlagMove,
  type RenameLeft,
  type RenameRecord,
} from "../lib/groupRename";
import { safeGetItem, safeSetItem } from "../lib/safeStorage";
import { TrashMenu } from "./sidebar/TrashMenu";
import { UnusedLine } from "./sidebar/UnusedLine";
import { useFacetFilter } from "./sidebar/useFacetFilter";
import { useSidebarSelection } from "./sidebar/useSidebarSelection";
import { useSidebarWidth } from "./sidebar/useSidebarWidth";

/** The phone drawer moves on the iOS sheet curve; reduced motion skips it. */
const DRAWER_MOTION = "max-md:duration-[400ms] max-md:ease-[cubic-bezier(0.32,0.72,0,1)] motion-reduce:transition-none";

/** Rows of the "Snoozed & archived" section. Outside `rowsId`'s "sidebar-rows-" namespace, so no Group,
 *  whatever its name, can share it. */
const SUNK_ROWS = "sidebar-sunk-rows";

interface Props {
  runtimeEpoch: string | null;
  onSessionMutation: (mutation: SessionMutation) => void;
  groupBy: SidebarGroupBy;
  sort: SidebarSort;
  onGroupByChange: (groupBy: SidebarGroupBy) => void;
  onSortChange: (sort: SidebarSort) => void;
  /** Groups. */
  groups: SidebarGroup[];
  /** Repository. */
  nestedGroups: NestedSidebarGroup[];
  /** Each profile's topmost hidden Groups, which the Hidden section heads even without rows. */
  hiddenGroups: Record<string, string[]>;
  /** Workspaces whose every session is trashed, computed by the parent from the unsliced list. */
  trashedWorkspaces?: Workspace[];
  /** Trashed sessions the daemon holds; the rows load on demand, so this keeps the Trash control visible before then. */
  trashedCount?: number;
  trashLoaded?: boolean;
  onLoadTrash?: () => void;
  onToggleRepo: (repoId: string) => void;
  onToggleSubgroup: (repoId: string, groupPath: string) => void;
  onMoveWorkspace: DragOptions["onMoveWorkspace"];
  onMoveRepository: DragOptions["onMoveRepository"];
  onMoveGroup: DragOptions["onMoveGroup"];
  activeId: string | null;
  /** The session the URL currently points at; lets an expanded sibling row tell it apart from the rest of its group. */
  activeSessionId: string | null;
  open: boolean;
  /** Closes from the phone backdrop or close button; a resize drag also closes and reopens it. */
  onOpenChange: (open: boolean) => void;
  onSelect: (workspaceId: string, sessionId: string | null) => void;
  onToggleGroup: (groupId: string) => void;
  onNew: (prefill?: { group?: string; scratch?: boolean }) => void;
  /** Reads the list now, after New group, Rename or the unused line has changed several Sessions. */
  onRefresh?: () => void;
  /** Moves a renamed Group's collapsed flags to its new path. */
  onGroupRenamed?: (from: string, to: string, flags: GroupFlagMove) => void;
  /** Opens the command palette from the sidebar's Search row. */
  onOpenPalette?: () => void;
  /** Phone: the list is a drawer from the left, opened and closed through `open`. */
  drawer?: boolean;
  /** Phone: the drawer's title is a Home button that calls this. */
  onHome?: () => void;
  /** The app's ⋯ items, which a phone's list carries in its title row. */
  menuItems?: OverflowItem[];
  onCreateSession: (repoPath: string) => void;
  onPinProject?: (repoPath: string) => void;
  onUnpinProject?: (group: SidebarGroup) => void;
  /** Opens project settings, registering the repo first if needed. */
  onEditProjectSettings?: (group: SidebarGroup) => void;
  /** Saved projects with no live session. */
  savedProjects: RepoGroup[];
  /** Every registered Project, which names the Filter menu's Project options. */
  projects?: ProjectInfo[];
  /** Sessions, Projects and plugin entries are all there, so a saved filter can be checked against them. */
  listsLoaded?: boolean;
  onAddProject: () => void;
  onEditProject: (project: ProjectInfo) => void;
  onRemoveProject: (group: RepoGroup) => void;
  onSettings: () => void;
  /** Beside Settings; left out on the compact rail. */
  serverSwitcher?: ReactNode;
  onDeleteSession?: (sessionIds: string[]) => void;
  /** Receives every session id of the trashed workspace. */
  onRestoreSession?: (sessionIds: string[]) => void;
  onEmptyTrash?: (workspaces: Workspace[]) => void;
  onRetryTrash: (target: TrashRecoveryTarget) => Promise<void>;
  onStopSession?: (sessionId: string) => void;
  onStartSession?: (sessionId: string) => void;
  onSwitchView?: (sessionId: string, toStructured: boolean, deviceLocal?: boolean) => void;
  readOnly?: boolean;
  /** False in CityHall client mode, where the Daemon refuses grouping, sort and Custom order writes. Group moves
   *  stay allowed under Custom. */
  canArrangeView?: boolean;
  /** False in CityHall client mode, which hides project management. */
  canManageProjects?: boolean;
  canToggleMcp?: boolean;
  pluginSortRef: { pluginId: string; entryId: string } | null;
  onPluginSortChange: (ref: { pluginId: string; entryId: string }) => void;
  /** Enables the "Suggested" Group, which shows only while the `sidebar` suggestions pref is on. */
  suggestions?: {
    /** Overrides the sidebar's `readOnly` for the Group. */
    readOnly?: boolean;
    cityhall?: boolean;
    onEditPreset?: (providerId: string, criterion: string) => void;
    onPrepare: (prefill: WizardPrefill) => void;
    onViewAll: () => void;
    onOpenSession: (sessionId: string) => void;
  };
}

/** A rename that ended part-way: its Retry button runs it again for `left`, what it didn't confirm. Dismissed, it stays
 *  as a record, so renaming from the field can still finish or undo it. */
interface RenameNotice extends RenameRecord {
  id: number;
  text: string;
  left: RenameLeft[];
  /** Why the last Retry didn't run, shown under the text, which keeps what the rename did. */
  refusal?: string;
  dismissed?: boolean;
}

// Kept per browser, like a draft: they are renames this browser started, and a reload must not lose them.
const RENAMES_KEY = "aoe-sidebar-partial-renames";
const KEPT_RENAMES = 20;

function loadRenames(): RenameNotice[] {
  try {
    const kept = JSON.parse(safeGetItem(RENAMES_KEY) ?? "[]") as RenameNotice[];
    const ids = (l: RenameLeft) => ({ ...l, ids: new Map(l.ids as unknown as [string, string][]) });
    return kept.map((n) => ({ ...n, left: n.left.map(ids), renamed: n.renamed.map(ids) }));
  } catch {
    return [];
  }
}

export function WorkspaceSidebar(props: Props) {
  const { groups, nestedGroups, trashedWorkspaces = [], activeId, activeSessionId, open, readOnly, groupBy } = props;
  const { settings: webSettings, update: updateWebSettings } = useWebSettings();
  // Only the in-flow sidebar has the handle that leaves the rail, so the phone page ignores a saved rail.
  const inFlow = useMediaQuery("(min-width: 768px)");
  const compact = webSettings.sidebarCompact && inFlow;
  const offline = useServerDown();
  const { effectiveWidth, panelRef, handleProps } = useSidebarWidth({
    compact,
    onCompactChange: (sidebarCompact) => updateWebSettings({ sidebarCompact }),
    open,
    onOpenChange: props.onOpenChange,
  });

  const pluginUiEntries = usePluginUiEntries();
  const pluginSorts = useMemo(() => pluginSortSpecs(pluginUiEntries), [pluginUiEntries]);
  const [saved] = useState(loadFilterBar);
  const facets = useFacetFilter(pluginUiEntries, saved?.facets);
  const pluginSortActive =
    props.pluginSortRef != null &&
    pluginSorts.some((s) => s.pluginId === props.pluginSortRef!.pluginId && s.entryId === props.pluginSortRef!.entryId);

  const dragClickGuard = useRef<DragClickGuard>(newDragClickGuard());
  useSuppressClickAfterDrag(dragClickGuard);

  const [filterOpen, setFilterOpen] = useState(saved !== null);
  const [filterQuery, setFilterQuery] = useState(saved?.text ?? "");
  const [newGroupOpen, setNewGroupOpen] = useState(false);
  const [needsYou, setNeedsYou] = useState(saved?.needsYou ?? false);
  const pluginAttention = usePluginAttention();
  const unreadCounts = useUnreadIndicatorEnabled();
  const filterRef = useRef<HTMLInputElement>(null);
  const needsYouRef = useRef<HTMLButtonElement>(null);
  const [sunkExpanded, toggleSunkExpanded] = usePersistedFlag("aoe-sidebar-sunk-expanded", false);
  // A folded section is this browser's view state, so it stays in localStorage only.
  const [hiddenExpanded, toggleHiddenExpanded] = usePersistedFlag("aoe-sidebar-hidden-expanded", false);
  const [hiddenFolded, setHiddenFolded] = useState<ReadonlySet<string>>(() => new Set());
  const toggleHiddenGroup = useCallback(
    (path: string) =>
      setHiddenFolded((prev) => {
        const next = new Set(prev);
        if (!next.delete(path)) next.add(path);
        return next;
      }),
    [],
  );
  // The compact rail has no filter controls, so a query typed earlier stops applying without being cleared.
  const activeFilterQuery = compact ? "" : filterQuery;
  const activeNeedsYou = needsYou && !compact;
  const q = activeFilterQuery.trim().toLowerCase();
  const isNested = groupBy === "project";
  const everyGroup = useMemo(
    () => (isNested ? nestedGroups.flatMap((ng) => ng.subgroups) : groups),
    [isNested, groups, nestedGroups],
  );
  const keepsNeedsYou = useCallback(
    (s: Workspace["sessions"][number]) => sessionNeedsYou(s, pluginAttention, unreadCounts),
    [pluginAttention, unreadCounts],
  );
  const menu = useMenuFilters(everyGroup, props.projects ?? [], facets, saved?.menu);
  // Only the saved picks are checked: one whose last Session goes while you look keeps its chip.
  const [unchecked, setUnchecked] = useState(saved !== null);
  if (unchecked && props.listsLoaded) {
    setUnchecked(false);
    if (filterOpen) menu.dropGone();
  }
  useEffect(() => {
    const bar = { text: filterQuery, needsYou, menu: menu.selection, facets: facets.selection };
    saveFilterBar(filterOpen ? bar : null);
  }, [filterOpen, filterQuery, needsYou, menu.selection, facets.selection]);
  // Like the text, menu picks stop applying on the compact rail, which has no bar.
  const menuOn = menu.chips.length > 0 && !compact;
  const sessionTests = useMemo(
    () =>
      [
        menuOn ? menu.sessionTest : null,
        menuOn ? facets.sessionTest : null,
        activeNeedsYou ? keepsNeedsYou : null,
      ].filter((t): t is SessionTest => t !== null),
    [menuOn, menu.sessionTest, facets.sessionTest, activeNeedsYou, keepsNeedsYou],
  );
  // Headers and the result line count the Sessions every test accepts.
  const countSession = useMemo(
    () => (sessionTests.length > 0 ? sessionPassesAll(sessionTests) : undefined),
    [sessionTests],
  );
  const pathTest = menuOn ? menu.pathTest : null;
  const hasFilter = !!q || menuOn || activeNeedsYou;

  const [filteredGroups, filteredNested] = useMemo(() => {
    if (!hasFilter) return [groups, nestedGroups] as const;
    const keep = makeRowFilter(q, pathTest ?? (() => true), sessionTests);
    return [filterFlat(groups, keep), filterNested(nestedGroups, keep)] as const;
  }, [hasFilter, q, pathTest, sessionTests, groups, nestedGroups]);
  // Global, whatever else is on: the chip says how many Sessions Needs you would show.
  const needsYouCount = useMemo(() => shownSessionCount(everyGroup, keepsNeedsYou), [everyGroup, keepsNeedsYou]);

  // An expanded sibling keeps its own optimistic override, which has to reconcile against its one session,
  // also after its siblings are gone. Groups repeats a workspace per Group, so the records come from every
  // slice of both groupings plus their session children.
  const triageWorkspaces = useMemo(() => {
    const slices = [groups, ...nestedGroups.map((n) => n.subgroups)]
      .flat()
      .flatMap((g) => g.workspaces.map((v) => v.workspace));
    return [...slices, ...sessionWorkspaces(slices)];
  }, [groups, nestedGroups]);
  const triage = useSidebarTriage(triageWorkspaces);
  const everySession = useMemo(() => triageWorkspaces.flatMap((ws) => ws.sessions), [triageWorkspaces]);
  const { onRefresh, onGroupRenamed } = props;
  // A renamed Group the list doesn't show leaves focus to the filter that hid it, or the list's options.
  useEffect(() => {
    const at = (testId: string) => panelRef.current?.querySelector<HTMLElement>(`[data-testid="${testId}"]`);
    settleRenameHandoff(() => at("sidebar-filter-menu") ?? at("sidebar-view-toggle"));
  }, [everySession, panelRef]);
  // Each partial rename's result, kept here because the header that started it can go with the refresh. Only that
  // rename finishing, or Dismiss, removes it.
  const [renameNotices, setRenameNotices] = useState(loadRenames);
  const noticeSeq = useRef(Math.max(0, ...renameNotices.map((n) => n.id)));
  useEffect(() => {
    safeSetItem(
      RENAMES_KEY,
      JSON.stringify(renameNotices, (_k, v: unknown) => (v instanceof Map ? [...v] : v)),
    );
  }, [renameNotices]);
  const shownNotices = renameNotices.filter((n) => !n.dismissed);
  // With the header gone and nothing focused, focus goes to the notice rather than the page.
  const noticeDismissRef = useCallback((button: HTMLButtonElement | null) => {
    if (button && (!document.activeElement || document.activeElement === document.body)) button.focus();
  }, []);
  // `retry` is the notice whose remaining profiles this run finishes; it takes the run's result. A rename from the
  // field with a recorded partial rename's names, either way round, continues that one.
  const runRename = useCallback(
    async (from: string, to: string, retry?: RenameNotice) => {
      const clearNew = profilesUnder(everySession, to).length === 0;
      const record = retry ? undefined : renameNotices.find((n) => continuation(n, from, to));
      const plan = record && continuation(record, from, to);
      const out = await renameGroupInProfiles(from, to, retry?.left ?? plan?.records, plan?.prior);
      const { refusal, notice, left, moved } = out;
      if (moved) onGroupRenamed?.(from, to, { keepOld: notice !== null, clearNew });
      const base = retry ?? (out.stale ? undefined : record);
      const renamed = [...(retry?.renamed ?? (base ? plan!.prior : [])), ...out.renamed];
      setRenameNotices((all) => {
        const was = out.stale ? all.filter((n) => n.id !== record!.id) : all;
        if (notice) {
          const next = { id: base?.id ?? ++noticeSeq.current, text: notice, from, to, left, renamed };
          return base ? was.map((n) => (n.id === base.id ? next : n)) : [next, ...was].slice(0, KEPT_RENAMES);
        }
        if (refusal) return retry ? was.map((n) => (n.id === retry.id ? { ...n, refusal } : n)) : was;
        return base ? was.filter((n) => n.id !== base.id) : was;
      });
      onRefresh?.();
      return refusal;
    },
    [everySession, renameNotices, onRefresh, onGroupRenamed],
  );
  const onRenameGroup = useCallback((from: string, to: string) => runRename(from, to), [runRename]);
  const [finishing, setFinishing] = useState<number | null>(null);
  const finishRename = (n: RenameNotice) => {
    setFinishing(n.id);
    void runRename(n.from, n.to, n).finally(() => setFinishing(null));
  };
  // Rows, not workspaces: Groups renders a workspace once per Group, and each row's actions belong to its
  // own session. Filtering keeps the selection, so ranges use `filtered`.
  const [orderedIds, rows] = useMemo(() => {
    const filteredAll = isNested ? filteredNested.flatMap((ng) => ng.subgroups) : filteredGroups;
    // A collapsed repo hides its children, so a range must skip the rows it hides.
    const rendered = isNested ? visibleSubgroups(filteredNested, hasFilter) : filteredGroups;
    const every = isNested ? nestedGroups.flatMap((ng) => ng.subgroups) : groups;
    // Needs you hides the footer. A filter opens the Hidden section and its Group headers.
    const footer = sunkExpanded && !activeNeedsYou;
    const hidden = { expanded: hiddenExpanded || hasFilter, folded: hasFilter ? undefined : hiddenFolded };
    return [
      renderedOrder(rendered, hasFilter, footer, filteredAll, hidden),
      every.flatMap((g) => g.workspaces),
    ] as const;
  }, [
    isNested,
    groups,
    nestedGroups,
    filteredGroups,
    filteredNested,
    hasFilter,
    sunkExpanded,
    activeNeedsYou,
    hiddenExpanded,
    hiddenFolded,
  ]);
  const selection = useSidebarSelection({
    rows,
    orderedIds,
    triage,
    readOnly,
    activeId,
    activeSessionId,
    onSelect: props.onSelect,
  });
  const { onBulkArchive } = selection;
  const unusedIds = useMemo(() => {
    const unused = rows.flatMap((v) => v.workspace.sessions).filter((s) => s.unused_since);
    return [...new Set(unused.map((s) => s.id))];
  }, [rows]);
  // CityHall, which decides the view, also refuses archiving them in one go.
  const showUnused = unusedIds.length > 0 && !compact && !hasFilter && !readOnly && props.canArrangeView !== false;

  // Archiving a whole group is a bigger hammer than one row, so it confirms first, like the TUI.
  const onArchiveGroup = useCallback(
    (group: SidebarGroup) => {
      const wss = archivableSessions(group);
      if (wss.length === 0) return;
      const noun = wss.length === 1 ? "session" : "sessions";
      if (!window.confirm(`Archive all ${wss.length} ${noun} in "${group.displayName}"?`)) return;
      onBulkArchive(wss, true);
    },
    [onBulkArchive],
  );

  const ctx: ListContext = {
    hasFilter,
    countSession,
    readOnly,
    offline,
    displayedActiveId: selection.displayedActiveId,
    displayedActiveSessionId: selection.displayedActiveSessionId,
    onNew: props.onNew,
    onCreateSession: props.onCreateSession,
    onPinProject: props.onPinProject,
    onUnpinProject: props.onUnpinProject,
    onEditProjectSettings: props.onEditProjectSettings,
    onArchiveGroup,
    onHideGroup: triage.groupHiddenToggle,
    onRenameGroup,
    rowProps: (v: SidebarWorkspaceView) => ({
      rowKey: v.key,
      workspace: v.workspace,
      runtimeEpoch: props.runtimeEpoch,
      onSessionMutation: props.onSessionMutation,
      isActive:
        v.workspace.id === selection.displayedActiveId &&
        (selection.displayedActiveSessionId == null ||
          v.workspace.sessions.some((s) => s.id === selection.displayedActiveSessionId)),
      isSelected: selection.isSelected(v.key),
      onActivate: selection.handleRowActivate,
      ...(v.workspace.sessions.length > 1 && {
        activeSessionId: props.activeSessionId,
        optimisticFor: triage.optimisticFor,
      }),
      onDelete: props.onDeleteSession,
      onStop: props.onStopSession,
      onStart: props.onStartSession,
      onSwitchView: props.onSwitchView,
      canToggleMcp: props.canToggleMcp,
      readOnly,
      optimistic: triage.optimisticFor(v.workspace),
      onPinToggle: triage.pinToggle,
      onArchiveToggle: triage.archiveToggle,
      onSnooze: triage.snooze,
      onUnreadToggle: triage.unreadToggle,
      onIgnoreToggle: triage.ignoreToggle,
      onHideToggle: triage.hideToggle,
      onReclaimOwnership: triage.reclaimOwnership,
      bulkApi: selection.rowBulkApi,
    }),
  };

  const savedProjectsMatchQuery =
    (props.canManageProjects ?? true) &&
    !!q &&
    props.savedProjects.some((p) => p.displayName.toLowerCase().includes(q) || p.repoPath.toLowerCase().includes(q));
  // A saved Project has no Session, so no Session or menu filter can keep it.
  const savedProjectsShown = savedProjectsMatchQuery && !activeNeedsYou && !menuOn;
  const hasResults = (isNested ? filteredNested.length : filteredGroups.length) > 0 || savedProjectsShown;
  // With no rows at all there is nothing to match, also while the list still loads under a saved filter.
  const noMatches = hasFilter && !hasResults && rows.length > 0;
  // Under a filter the Projects section lists only Projects the text matches, so with none it would only be noise.
  const showProjects = !hasFilter || savedProjectsShown;
  const sunk = activeNeedsYou
    ? []
    : sunkViews(isNested ? filteredNested.flatMap((ng) => ng.subgroups) : filteredGroups);

  // Rows reorder within their header and headers among themselves, but not while a plugin sort or facet decides
  // which rows show. A header drag also waits for any filter, which hides headers.
  const viewLocked = !!readOnly || props.canArrangeView === false;
  const lockReason = readOnly
    ? "This Daemon is read-only."
    : props.canArrangeView === false
      ? "Managed by CityHall."
      : null;
  const pluginDecides = pluginSortActive || (menuOn && facets.activeFacets.length > 0);
  const rowsDisabled = viewLocked || pluginDecides;
  const drag: DragOptions = {
    rowsDisabled,
    repoHeadersDisabled: rowsDisabled || hasFilter,
    // CityHall allows Group moves but not the switch to Custom a drag under another sort makes.
    groupHeadersDisabled:
      !!readOnly || pluginDecides || hasFilter || (props.canArrangeView === false && props.sort !== "custom"),
    onMoveWorkspace: props.onMoveWorkspace,
    onMoveRepository: props.onMoveRepository,
    onMoveGroup: props.onMoveGroup,
    dragClickGuard,
  };

  // Closing the bar clears every filter in it, so nothing stays hidden by a filter you can't see.
  const toggleFilter = () => {
    setFilterOpen((o) => {
      if (o) {
        setFilterQuery("");
        setNeedsYou(false);
        menu.clear();
        facets.clearFacets();
      }
      return !o;
    });
    if (!filterOpen) requestAnimationFrame(() => filterRef.current?.focus());
  };

  const clearAll = () => {
    setFilterQuery("");
    setNeedsYou(false);
    menu.clear();
    facets.clearFacets();
    // The pressed button goes with the filters. Every filter lives in the bar, so its field is there.
    filterRef.current?.focus();
  };

  // A row the arrow keys focus scrolls into view clear of the pinned title row, which grows with the filter bar and its chips.
  const padScrollerForPinnedRow = useCallback((el: HTMLDivElement | null) => {
    const scroller = el?.parentElement;
    if (!el || !scroller) return;
    const observer = new ResizeObserver(() => {
      scroller.style.scrollPaddingTop = `${el.offsetHeight}px`;
    });
    observer.observe(el);
    return () => observer.disconnect();
  }, []);

  const searchPrimerRef = useRef<HTMLInputElement>(null);
  const openSearch = () => {
    searchPrimerRef.current?.focus();
    props.onOpenPalette?.();
  };

  // A phone lists sessions as Muse does, in a drawer under the page, which slides aside to uncover it and hides once
  // it has slid back. It runs the full height on a solid colour, which iOS 26 extends under its bars. Only hiding is
  // delayed: a visibility transition starts hidden, so an opening one would refuse focus for its first frame.
  const phoneClass = props.drawer
    ? `max-md:fixed max-md:inset-y-0 max-md:left-0 max-md:z-0 max-md:!w-[var(--aoe-drawer-w)] max-md:pt-(--page-top) max-md:bg-surface-950 ${
        open ? "" : `max-md:invisible max-md:transition-[visibility] ${DRAWER_MOTION}`
      }`
    : "max-md:hidden";
  return (
    <SidebarCompactContext.Provider value={compact}>
      <div
        role="navigation"
        aria-label="Sessions sidebar"
        tabIndex={-1}
        ref={panelRef}
        style={{ width: effectiveWidth }}
        data-compact={compact ? "true" : undefined}
        className={`${phoneClass} flex flex-col h-full min-h-0 shrink-0 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-brand-500 ${
          open ? "" : "md:hidden"
        }`}
      >
        {/* New session and Search scroll away with the list, as Claude's do; the list's title row, with its list options
            and filters, stays at the top. */}
        <div className="flex-1 min-h-0 overflow-y-auto overflow-x-hidden">
          <SidebarNav
            compact={compact}
            offline={offline}
            open={open}
            onNew={() => props.onNew()}
            onSearch={props.onOpenPalette}
          />
          {/* The canvas gradient, fixed to the viewport, so the pinned row matches what it scrolls over. */}
          <div
            ref={padScrollerForPinnedRow}
            className="sticky top-0 z-10 max-md:bg-surface-950 md:chrome-canvas md:bg-fixed md:border-b md:border-surface-700/40"
          >
            <SidebarToolbar
              compact={compact}
              groupBy={groupBy}
              sort={props.sort}
              onGroupByChange={props.onGroupByChange}
              onSortChange={props.onSortChange}
              lockReason={lockReason}
              // CityHall allows creating Groups.
              onNewGroup={() => setNewGroupOpen(true)}
              newGroupDisabled={offline}
              newGroupLocked={!!readOnly}
              pluginSorts={pluginSorts}
              pluginSortRef={props.pluginSortRef}
              onPluginSortChange={props.onPluginSortChange}
              filterOpen={filterOpen}
              onToggleFilter={toggleFilter}
              onHome={props.onHome}
              phoneMenu={props.menuItems && <OverflowMenu items={props.menuItems} phoneFloating />}
            />

            {filterOpen && !compact && (
              <div className="px-3 pb-2 flex flex-col gap-1.5">
                {/* The Filter menu's popover is positioned against this row, so it never outgrows a narrow sidebar. */}
                <div role="search" className="relative flex items-center gap-1.5">
                  <div className="relative flex min-w-0 flex-1 items-center">
                    <Search size={14} aria-hidden className="pointer-events-none absolute left-2.5 text-text-dim" />
                    <input
                      ref={filterRef}
                      type="text"
                      value={filterQuery}
                      onChange={(e) => setFilterQuery(e.target.value)}
                      onKeyDown={(e) => {
                        if (e.key !== "Escape") return;
                        // Text clears first; Escape in an empty field hides the bar.
                        if (filterQuery) setFilterQuery("");
                        else toggleFilter();
                      }}
                      // The field handles Escape itself, so the app's Escape (dialogs, the file viewer) stays out.
                      data-owns-escape="open"
                      placeholder="Filter sessions"
                      aria-label="Filter Sessions by Title, branch, path, Agent or group"
                      data-testid="sidebar-filter-input"
                      className="min-w-0 flex-1 h-[34px] max-md:h-11 bg-surface-800 border border-surface-700 rounded-md pl-8 pr-8 md:text-body max-md:text-[16px] text-text-primary placeholder:text-text-dim focus:border-brand-600 focus:outline-none"
                    />
                    {filterQuery && (
                      <button
                        type="button"
                        aria-label="Clear text"
                        data-testid="sidebar-filter-clear-text"
                        onClick={() => {
                          setFilterQuery("");
                          filterRef.current?.focus();
                        }}
                        className="absolute right-1 inline-flex items-center justify-center w-6 h-6 max-md:w-11 max-md:h-11 rounded text-text-dim hover:text-text-primary cursor-pointer focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500"
                      >
                        <X size={14} aria-hidden />
                      </button>
                    )}
                  </div>
                  <FilterMenu sections={menu.sections} activeCount={menu.chips.length} />
                </div>
                <div className="flex flex-wrap items-center gap-1.5">
                  <button
                    ref={needsYouRef}
                    type="button"
                    aria-pressed={needsYou}
                    onClick={() => setNeedsYou((v) => !v)}
                    data-testid="sidebar-filter-needs-you"
                    title="Show only sessions that need you"
                    className={`shrink-0 inline-flex items-center gap-1 h-[26px] max-md:h-11 px-2 rounded-full border text-[12px] md:text-meta cursor-pointer transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500 ${
                      needsYou
                        ? "border-brand-600 bg-brand-500/15 text-brand-500"
                        : "border-surface-700 text-text-secondary hover:text-text-primary hover:bg-surface-700/40"
                    }`}
                  >
                    <span aria-hidden>⠃</span>
                    Needs you
                    <span data-testid="sidebar-filter-needs-you-count" className="tabular-nums">
                      {needsYouCount}
                    </span>
                    {needsYou && <X size={12} aria-hidden />}
                  </button>
                  <FilterChips chips={menu.chips} fallbackRef={needsYouRef} />
                </div>
              </div>
            )}

            {hasFilter && !compact && (
              <div className="px-3 pb-2 flex items-center justify-between gap-2 text-[12px] md:text-meta text-text-muted">
                <span role="status" data-testid="sidebar-filter-result">
                  {shownSessionCount(
                    isNested ? filteredNested.flatMap((ng) => ng.subgroups) : filteredGroups,
                    countSession,
                  )}{" "}
                  of {shownSessionCount(everyGroup)} Sessions
                </span>
                <button
                  type="button"
                  onClick={clearAll}
                  data-testid="sidebar-filter-clear-all"
                  className="shrink-0 max-md:h-11 px-1 rounded text-text-secondary hover:text-text-primary cursor-pointer focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500"
                >
                  Clear all
                </button>
              </div>
            )}
          </div>
          <div className={`pt-1 ${compact ? "px-[4px]" : "px-2"}`}>
            {shownNotices.map((n) => (
              <div
                key={n.id}
                role="alert"
                data-testid="sidebar-rename-notice"
                className="mb-1 flex items-start gap-1 rounded-md border border-status-error/30 bg-status-error/10 py-1.5 pl-2.5 text-meta text-text-primary"
              >
                <div className="min-w-0 flex-1">
                  <p>{n.text}</p>
                  {n.refusal && (
                    <p data-testid="sidebar-rename-notice-refusal" className="text-text-secondary">
                      {n.refusal}
                    </p>
                  )}
                  {n.left.length > 0 && (
                    <button
                      type="button"
                      disabled={finishing !== null}
                      onClick={() => finishRename(n)}
                      className="-ml-1 mt-0.5 max-md:h-11 px-1 rounded font-medium text-text-secondary hover:text-text-primary cursor-pointer disabled:cursor-default disabled:opacity-50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500"
                    >
                      Retry in {inProfiles(n.left.map((l) => l.profile))}
                    </button>
                  )}
                </div>
                <button
                  ref={noticeDismissRef}
                  type="button"
                  onClick={() =>
                    setRenameNotices((was) => was.map((m) => (m.id === n.id ? { ...m, dismissed: true } : m)))
                  }
                  aria-label="Dismiss"
                  className="-my-1 size-7 max-md:size-11 shrink-0 inline-flex items-center justify-center rounded-md text-base leading-none text-text-subtle hover:text-text-primary cursor-pointer"
                >
                  &times;
                </button>
              </div>
            ))}
            {showUnused && <UnusedLine ids={unusedIds} offline={offline} onRefresh={props.onRefresh} />}
            {isNested ? (
              <NestedGroupList
                ctx={ctx}
                groups={filteredNested}
                fullGroups={nestedGroups}
                drag={drag}
                onToggleRepo={props.onToggleRepo}
                onToggleSubgroup={props.onToggleSubgroup}
              />
            ) : (
              <FlatGroupList
                ctx={ctx}
                groups={filteredGroups}
                fullGroups={groups}
                drag={drag}
                onToggleGroup={props.onToggleGroup}
              />
            )}

            <HiddenSection
              ctx={ctx}
              groups={isNested ? filteredNested.flatMap((ng) => ng.subgroups) : filteredGroups}
              fullGroups={everyGroup}
              hiddenGroups={props.hiddenGroups}
              expanded={hiddenExpanded}
              onToggle={toggleHiddenExpanded}
              folded={hiddenFolded}
              onToggleGroup={toggleHiddenGroup}
            />

            {sunk.length > 0 && (
              <div data-testid="sidebar-sunk-section">
                <button
                  onClick={toggleSunkExpanded}
                  onKeyDown={onSidebarArrowKey}
                  data-testid="sidebar-sunk-toggle"
                  aria-expanded={sunkExpanded}
                  // A header for the arrow keys like a Group's, so Left on one of its rows comes back here.
                  aria-controls={SUNK_ROWS}
                  {...{ [NAV_ITEM]: "" }}
                  className={`w-full flex items-center gap-2 py-1.5 rounded-md md:text-meta font-medium text-text-dim hover:text-text-secondary hover:bg-surface-800/60 cursor-pointer transition-colors border-t border-surface-800/60 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-brand-500 max-md:mt-4 max-md:border-t-0 max-md:text-[12px] max-md:uppercase max-md:tracking-[0.06em] max-md:font-semibold ${
                    compact ? "px-2" : "px-3 md:tracking-widest"
                  }`}
                >
                  <FoldChevron
                    className={`shrink-0 transition-transform duration-75 ${sunkExpanded ? "" : "-rotate-90"}`}
                  />
                  {/* Only a folded section counts; the count does not fit the compact rail. */}
                  <span className="truncate">
                    Snoozed &amp; archived{compact || sunkExpanded ? "" : ` (${sunk.length})`}
                  </span>
                </button>
                <div id={SUNK_ROWS} {...{ [ROWS]: "" }}>
                  {sunkExpanded && sunk.map((v) => <SessionRow key={v.key} {...ctx.rowProps(v)} indented />)}
                </div>
              </div>
            )}

            {(props.canManageProjects ?? true) && showProjects && (
              <ProjectsSection
                projects={props.savedProjects}
                drawsRepoHeaders={isNested}
                query={q}
                readOnly={readOnly}
                offline={offline}
                onCreateSession={props.onCreateSession}
                onAddProject={props.onAddProject}
                onEditProject={props.onEditProject}
                onRemoveProject={props.onRemoveProject}
              />
            )}

            {noMatches && (
              <div className="px-4 py-8 text-center" data-testid="sidebar-filter-empty">
                <p className="text-sm font-medium text-text-secondary">No Sessions match</p>
                <p className="mt-1 text-[13px] md:text-body text-text-muted">
                  {noMatchSentence(activeFilterQuery.trim(), activeNeedsYou, menuOn)}
                </p>
                <button
                  type="button"
                  onClick={clearAll}
                  className="mt-4 inline-flex items-center h-8 max-md:h-11 px-3 rounded-md border border-surface-700 text-[13px] md:text-body text-text-secondary hover:text-text-primary hover:bg-surface-700/40 cursor-pointer focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500"
                >
                  Clear filters
                </button>
              </div>
            )}

            {/* Unreachable, the list is unknown rather than empty; the banner above says why. */}
            {!hasResults && !noMatches && !offline && (
              <div className="px-4 py-10 text-center" data-testid="sidebar-empty-state">
                <p className="text-sm font-medium text-text-secondary">No sessions yet</p>
                <p className="mt-1 text-[13px] md:text-body text-text-muted">
                  Create a session to start working in a repo.
                </p>
                <button
                  onClick={() => props.onNew()}
                  disabled={offline}
                  className="mt-4 inline-flex items-center gap-1.5 rounded-md bg-brand-600 px-3 py-1.5 text-[13px] md:text-body font-medium text-text-on-brand hover:bg-brand-hover cursor-pointer transition-colors disabled:opacity-40 disabled:cursor-not-allowed disabled:hover:bg-brand-600"
                >
                  <PlusIcon size={14} />
                  New session
                </button>
              </div>
            )}

            {props.suggestions && <SidebarSuggestions readOnly={readOnly} {...props.suggestions} />}
          </div>
        </div>

        {/* The rail is a fixed 88px, so its controls stack to fit a scaled root font. */}
        <div
          className={`relative p-2 max-md:px-4 max-md:pb-[max(0.75rem,env(safe-area-inset-bottom))] max-md:sticky max-md:bottom-0 max-md:bg-surface-950 max-md:gap-2 max-md:flex-wrap flex items-center ${
            compact ? "flex-col gap-2" : "gap-1"
          }`}
        >
          {!compact && props.serverSwitcher}
          {(trashedWorkspaces.length > 0 || (props.trashedCount ?? 0) > 0) && (
            <TrashMenu
              trashedWorkspaces={trashedWorkspaces}
              trashedCount={props.trashedCount ?? 0}
              loaded={props.trashLoaded ?? true}
              onLoad={() => props.onLoadTrash?.()}
              readOnly={readOnly}
              runtimeEpoch={props.runtimeEpoch}
              onRetryTrash={props.onRetryTrash}
              onOpen={selection.handleRowActivate}
              onRestore={(ids) => props.onRestoreSession?.(ids)}
              onDelete={(ids) => props.onDeleteSession?.(ids)}
              onEmptyTrash={(workspaces) => props.onEmptyTrash?.(workspaces)}
            />
          )}
          <button
            onClick={props.onSettings}
            // A phone's row reads as Muse's: settings, search, then a new session.
            className="w-8 h-8 shrink-0 flex items-center justify-center text-text-secondary hover:text-text-primary hover:bg-surface-800/50 cursor-pointer rounded-md transition-colors max-md:-order-1 max-md:w-11 max-md:h-11 max-md:rounded-full max-md:float-control"
            title="Settings"
            aria-label="Settings"
          >
            <StrokeIcon size={16} strokeWidth="1.5">
              <path d="M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2z" />
              <circle cx="12" cy="12" r="3" />
            </StrokeIcon>
          </button>
          {/* Beside Settings on a wide screen; a phone gives it a line of its own above its controls. */}
          <div className="contents max-md:flex max-md:order-first max-md:basis-full">
            <SidebarSystemHealth />
          </div>
          {props.drawer && (
            <div className="order-first basis-full md:hidden">
              <PluginPageDrawerRows />
            </div>
          )}
          {/* Wide screens keep Search and New session in the row above the list. */}
          {!compact && props.onOpenPalette && (
            // iOS raises the keyboard only for a focus inside the tap, and the palette's input mounts after it: this
            // takes the focus first, and the palette's input then takes it over with the keyboard already up.
            <input
              ref={searchPrimerRef}
              data-focus-primer
              aria-hidden="true"
              tabIndex={-1}
              className="md:hidden fixed top-0 left-0 w-px h-px opacity-0 pointer-events-none text-[16px]"
            />
          )}
          {!compact && props.onOpenPalette && (
            <button
              type="button"
              onClick={openSearch}
              data-testid="sidebar-search-pill"
              className="md:hidden flex-1 min-w-0 h-11 px-4 flex items-center gap-2 rounded-full float-control text-[15px] text-text-dim cursor-pointer active:scale-[0.98] transition-transform"
            >
              <Search className="size-[18px] shrink-0" strokeWidth={1.75} aria-hidden />
              Search
            </button>
          )}
          {!compact && (
            <button
              type="button"
              onClick={() => props.onNew()}
              disabled={offline}
              aria-label="New session"
              title="New session"
              data-testid="sidebar-new-session-pill"
              className="md:hidden w-11 h-11 shrink-0 flex items-center justify-center rounded-full bg-text-primary text-surface-950 shadow-(--pill-shadow) cursor-pointer active:scale-95 transition-transform disabled:opacity-40"
            >
              <Plus className="size-[22px]" strokeWidth={1.9} aria-hidden />
            </button>
          )}
        </div>
      </div>
      {newGroupOpen && (
        <NewGroupDialog
          sessions={[...new Map(rows.flatMap((v) => v.workspace.sessions).map((s) => [s.id, s])).values()]}
          selectedId={activeSessionId}
          structuredOnly={props.canArrangeView === false}
          onCancel={() => setNewGroupOpen(false)}
          onCreated={() => {
            setNewGroupOpen(false);
            props.onRefresh?.();
          }}
        />
      )}
      {/* Hidden with the panel so no dead drag bar lingers when the sidebar is closed. On a touch screen the
         pseudo-element widens the hit area outward, clear of the rows, and touch-action lets it drag instead of scroll. */}
      <div
        data-testid="sidebar-resize-handle"
        {...handleProps}
        className={`${open ? "hidden md:block" : "hidden"} relative z-20 w-1 cursor-col-resize shrink-0 touch-none hover:bg-brand-600/50 focus-visible:bg-brand-600/50 focus-visible:outline-none pointer-coarse:before:absolute pointer-coarse:before:inset-y-0 pointer-coarse:before:left-0 pointer-coarse:before:-right-2 pointer-coarse:before:content-[''] transition-colors duration-75`}
      />
    </SidebarCompactContext.Provider>
  );
}
