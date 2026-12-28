import type { SessionStatus, Workspace } from "../../lib/types";
import {
  nestChildRows,
  sidebarGroupHasLiveWorkspace,
  type NestedSidebarGroup,
  type SidebarGroup,
  type SidebarWorkspaceView,
} from "../../lib/sidebarGroups";
import {
  showsUnread,
  workspaceIsHidden,
  workspaceIsListed,
  workspaceIsSunk,
  workspaceIsTrashed,
} from "../../lib/sidebarSort";

function workspaceMatchesQuery(ws: Workspace, q: string): boolean {
  return (
    ws.displayName.toLowerCase().includes(q) ||
    ws.projectPath.toLowerCase().includes(q) ||
    (ws.branch?.toLowerCase().includes(q) ?? false) ||
    ws.agents.some((a) => a.toLowerCase().includes(q)) ||
    ws.sessions.some((s) => s.title.toLowerCase().includes(q))
  );
}

type Session = Workspace["sessions"][number];
export type SessionTest = (s: Session) => boolean;

/** True when one Session passes every test; with no tests, every Session does. */
export const sessionPassesAll =
  (tests: SessionTest[]): SessionTest =>
  (s) =>
    tests.every((t) => t(s));

/** A row survives when it or any enclosing header name matches `q`, its path passes, and one of its Sessions passes
 *  every Session test, so two Sessions can't each meet half of them. */
export function makeRowFilter(q: string, pathPasses: (projectPath: string) => boolean, sessionTests: SessionTest[]) {
  const passes = sessionPassesAll(sessionTests);
  return (v: SidebarWorkspaceView, ...groupNames: string[]) =>
    (!q || workspaceMatchesQuery(v.workspace, q) || groupNames.some((n) => n.toLowerCase().includes(q))) &&
    pathPasses(v.workspace.projectPath) &&
    (sessionTests.length === 0 || v.workspace.sessions.some(passes));
}

/** The Filter menu's Status, Agent and Project picks. */
export interface MenuSelection {
  status: ReadonlySet<string>;
  agent: ReadonlySet<string>;
  project: ReadonlySet<string>;
}

/** What the Status section lists. */
export type MenuStatus = SessionStatus | "Unread";

/** A Session with the unread dot is Unread and not its Status, so each Session counts once. */
const menuStatus = (s: Session, unreadOn: boolean): MenuStatus => (unreadOn && showsUnread(s) ? "Unread" : s.status);

/** Options within a section combine with OR; an empty section passes everything. */
export function menuTests(
  sel: MenuSelection,
  unreadOn: boolean,
): { session: SessionTest | null; path: (projectPath: string) => boolean } {
  const any = (set: ReadonlySet<string>, value: string) => set.size === 0 || set.has(value);
  const status = new Set(sel.status);
  // An Unread pick waits while the indicator is off, as a plugin's does while its facet is missing.
  if (!unreadOn) status.delete("Unread");
  return {
    session:
      status.size + sel.agent.size === 0 ? null : (s) => any(status, menuStatus(s, unreadOn)) && any(sel.agent, s.tool),
    path: (projectPath) => any(sel.project, projectPath),
  };
}

type RowFilter = ReturnType<typeof makeRowFilter>;

/** Filters each group's rows and drops groups left empty. Rows are nested again, since a child whose parent is hidden
 *  becomes top level; `sortRank` puts it back at its place under the sort. A headerless subgroup has no name of its
 *  own to match. */
function filterLevel<G extends SidebarGroup>(groups: G[], keep: RowFilter, ...parentNames: string[]): G[] {
  return groups
    .map((g) => {
      const names = g.headerless ? parentNames : [g.displayName, ...parentNames];
      return {
        ...g,
        workspaces: nestChildRows(
          g.workspaces.filter((v) => keep(v, ...names)),
          g.nestRollUp,
        ),
      };
    })
    .filter((g) => g.workspaces.length > 0);
}

export function filterFlat(groups: SidebarGroup[], keep: RowFilter): SidebarGroup[] {
  return filterLevel(groups, keep);
}

export function filterNested(groups: NestedSidebarGroup[], keep: RowFilter): NestedSidebarGroup[] {
  return groups
    .map((ng) => ({ repo: ng.repo, subgroups: filterLevel(ng.subgroups, keep, ng.repo.displayName) }))
    .filter((ng) => ng.subgroups.length > 0);
}

/** Each Session of the rows above the footer once, with its row's project path: what an expanded row lists, archived
 *  and snoozed siblings of a live Session included. A Groups slice holds only its Group's Sessions, so a workspace
 *  spanning Groups yields each Session once. The Filter menu's options and counts read it; `rowSessionCount` counts
 *  the same Sessions. */
export function shownSessions(groups: SidebarGroup[]): { session: Session; projectPath: string }[] {
  return groups.flatMap((g) =>
    g.workspaces.flatMap((v) =>
      workspaceIsSunk(v.workspace)
        ? []
        : v.workspace.sessions.map((session) => ({ session, projectPath: v.workspace.projectPath })),
    ),
  );
}

/** Sessions of the rows above the footer, as an expanded row lists them (archived and snoozed siblings of a live
 *  Session included), or only those `keep` accepts. A Groups slice holds only its Group's Sessions, so a workspace
 *  spanning Groups counts each Session once. */
export function rowSessionCount(rows: SidebarWorkspaceView[], keep: SessionTest = () => true): number {
  return rows.reduce((n, v) => (workspaceIsSunk(v.workspace) ? n : n + v.workspace.sessions.filter(keep).length), 0);
}

/** `rowSessionCount` over every group's rows. */
export function shownSessionCount(groups: SidebarGroup[], keep?: SessionTest): number {
  return groups.reduce((n, g) => n + rowSessionCount(g.workspaces, keep), 0);
}

/** Statuses in the Filter menu's order. */
export const MENU_STATUSES: MenuStatus[] = [
  "Waiting",
  "Running",
  "Unread",
  "Idle",
  "Error",
  "Starting",
  "Stopped",
  "Unknown",
  "Creating",
  "Deleting",
];

/** Shown Sessions per Status, Agent and project path, for the Filter menu's options. */
export function menuOptionCounts(groups: SidebarGroup[], unreadOn: boolean) {
  const counts = {
    status: new Map<string, number>(),
    agent: new Map<string, number>(),
    project: new Map<string, number>(),
  };
  const bump = (m: Map<string, number>, k: string) => m.set(k, (m.get(k) ?? 0) + 1);
  for (const { session, projectPath } of shownSessions(groups)) {
    bump(counts.status, menuStatus(session, unreadOn));
    bump(counts.agent, session.tool);
    bump(counts.project, projectPath);
  }
  return counts;
}

/** The empty filtered list's sentence, naming the filters that are on. */
export function noMatchSentence(query: string, needsYou: boolean, menuFilters: boolean): string {
  const clauses = [...(query ? [`matches \u201c${query}\u201d`] : []), ...(menuFilters ? ["passes the filters"] : [])];
  if (clauses.length === 0) return needsYou ? "Nothing is waiting for you." : "Nothing matches.";
  return `${needsYou ? "Nothing waiting for you" : "Nothing"} ${clauses.join(" and ")}.`;
}

/** The subgroups the Repository grouping renders: a collapsed repo hides every subgroup under it. */
export function visibleSubgroups(groups: NestedSidebarGroup[], expandAll: boolean): SidebarGroup[] {
  return groups.flatMap((ng) => (expandAll || !ng.repo.collapsed ? ng.subgroups : []));
}

/** Footer order: archived rows newest archived first, then snoozed rows soonest wake first, then the rest newest
 *  accessed first. Trashed sessions do not contribute to the order. */
function sinkRank(ws: Workspace): [bucket: number, key: number] {
  const sessions = ws.sessions.filter((s) => s.trashed_at == null);
  const times = (pick: (s: Workspace["sessions"][number]) => string | null | undefined) =>
    sessions.flatMap((s) => {
      const ms = Date.parse(pick(s) ?? "");
      return Number.isFinite(ms) ? [ms] : [];
    });
  // An empty list gives -Infinity from max and Infinity from min, so an unparsable time sorts last.
  if (sessions.some((s) => s.archived_at != null)) return [0, -Math.max(...times((s) => s.archived_at))];
  if (sessions.some((s) => s.snoozed_until != null)) return [1, Math.min(...times((s) => s.snoozed_until))];
  return [2, -Math.max(...times((s) => s.last_accessed_at))];
}

function compareSunk(a: Workspace, b: Workspace): number {
  const [ab, ak] = sinkRank(a);
  const [bb, bk] = sinkRank(b);
  return ab - bb || (ak === bk ? 0 : ak < bk ? -1 : 1);
}

// Deduped by workspace: Groups slices one workspace into a Group per session group, so the
// footer lists it once with every archived session from those slices. First slice wins for
// the row identity. Rows follow `compareSunk` across groups, whatever the sidebar sort.
export const sunkViews = (groups: SidebarGroup[]) => {
  const byId = new Map<string, SidebarWorkspaceView>();
  for (const g of groups) {
    for (const v of g.workspaces) {
      if (!workspaceIsSunk(v.workspace) || workspaceIsTrashed(v.workspace)) continue;
      const kept = byId.get(v.workspace.id);
      if (!kept) {
        byId.set(v.workspace.id, v);
        continue;
      }
      const alreadyShown = new Set(kept.workspace.sessions.map((s) => s.id));
      const extra = v.workspace.sessions.filter((s) => !alreadyShown.has(s.id));
      if (extra.length > 0) {
        byId.set(v.workspace.id, {
          ...kept,
          workspace: { ...kept.workspace, sessions: [...kept.workspace.sessions, ...extra] },
        });
      }
    }
  }
  return [...byId.values()].sort((a, b) => compareSunk(a.workspace, b.workspace));
};

/** The rows a hidden Group hides, under that Group's header in the Hidden section. */
export interface HiddenGroupRows {
  path: string;
  views: SidebarWorkspaceView[];
}

/** The Hidden section in list order: a header per hidden Group, then the rows hidden on their own. */
export function hiddenRows(groups: SidebarGroup[]): { groups: HiddenGroupRows[]; loose: SidebarWorkspaceView[] } {
  const byPath = new Map<string, SidebarWorkspaceView[]>();
  const loose: SidebarWorkspaceView[] = [];
  const seen = new Set<string>();
  for (const g of groups) {
    for (const v of g.workspaces) {
      if (!workspaceIsHidden(v.workspace) || seen.has(v.key)) continue;
      seen.add(v.key);
      // One hiding mark per row, so its first Session names the Group.
      const path = v.workspace.sessions[0]?.hidden_group;
      if (path == null) loose.push(v);
      else byPath.set(path, [...(byPath.get(path) ?? []), v]);
    }
  }
  return { groups: [...byPath].map(([path, views]) => ({ path, views })), loose };
}

/** Rendered row keys in render order, so Shift+click ranges only span visible rows. `allGroups` supplies the
 *  Hidden section and the footer, which ignore group collapse; the footer lists each workspace once. A Hidden
 *  section header in `hiddenFolded` hides its rows. */
export function renderedOrder(
  groups: SidebarGroup[],
  expandAll: boolean,
  sunkExpanded: boolean,
  allGroups: SidebarGroup[] = groups,
  hidden: { expanded: boolean; folded?: ReadonlySet<string> } = { expanded: false },
): string[] {
  const keys = new Set<string>();
  for (const g of groups) {
    if (!sidebarGroupHasLiveWorkspace(g) || !(expandAll || !g.collapsed)) continue;
    for (const v of g.workspaces) if (workspaceIsListed(v.workspace)) keys.add(v.key);
  }
  if (hidden.expanded) {
    const section = hiddenRows(allGroups);
    for (const h of section.groups) if (!hidden.folded?.has(h.path)) for (const v of h.views) keys.add(v.key);
    for (const v of section.loose) keys.add(v.key);
  }
  if (sunkExpanded) for (const v of sunkViews(allGroups)) keys.add(v.key);
  return [...keys];
}
