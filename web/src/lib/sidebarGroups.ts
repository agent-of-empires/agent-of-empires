import type { ProjectInfo, RepoGroup, SessionResponse, Workspace, WorkspaceStatus } from "./types";
import { isSessionActive } from "./session";
import {
  compareNames,
  descending,
  headerTimeMs,
  workspaceIsPinned,
  workspaceIsSunk,
  type HeaderTimeSort,
} from "./sidebarSort";
import { MULTI_REPO_GROUP_ID, SCRATCH_GROUP_ID } from "../hooks/useRepoGroups";

// Bucket for sessions with no `group_path`; also a localStorage collapse key.
export const UNGROUPED_GROUP_ID = "__ungrouped__";

// Header affordances per grouping, gated here instead of by `kind` checks while rendering.
export interface SidebarGroupCapabilities {
  create: "repo" | "generic";
}

// Under Groups `sessions` is a per-group slice, so use `workspace.id` for actions and `key` only for render/DnD identity.
export interface SidebarWorkspaceView {
  key: string;
  workspace: Workspace;
  /** Levels below a parent Session shown in the same list; absent for a top-level row. */
  depth?: number;
}

/** Moves each child Session's row right under its parent's, keeping `views`' order among siblings. A row whose parent
 *  is not shown in this list stays top level, as does a pinned one, which floats to the top. */
export function nestChildRows(views: SidebarWorkspaceView[]): SidebarWorkspaceView[] {
  const bySession = new Map<string, SidebarWorkspaceView>();
  for (const v of views) {
    if (!workspaceIsSunk(v.workspace)) for (const s of v.workspace.sessions) bySession.set(s.id, v);
  }
  const children = new Map<SidebarWorkspaceView, SidebarWorkspaceView[]>();
  const roots: SidebarWorkspaceView[] = [];
  for (const v of views) {
    const parentId = v.workspace.sessions[0]?.parent_session_id;
    const parent = parentId ? bySession.get(parentId) : undefined;
    if (!parent || parent === v || workspaceIsSunk(v.workspace) || workspaceIsPinned(v.workspace)) roots.push(v);
    else children.set(parent, [...(children.get(parent) ?? []), v]);
  }
  const out: SidebarWorkspaceView[] = [];
  const placed = new Set<SidebarWorkspaceView>();
  const place = (v: SidebarWorkspaceView, depth: number) => {
    if (placed.has(v)) return;
    placed.add(v);
    out.push((v.depth ?? 0) === depth ? v : { ...v, depth });
    for (const child of children.get(v) ?? []) place(child, depth + 1);
  };
  for (const v of roots) place(v, 0);
  // Only a parent cycle leaves rows unplaced; list them rather than drop them.
  for (const v of views) place(v, 0);
  return out;
}

export interface SidebarGroup {
  id: string;
  kind: "repo" | "sessionGroup";
  displayName: string;
  /** `owner@host` of the Repository's remote; repo groups only. */
  remoteOwnerKey: string | null;
  workspaces: SidebarWorkspaceView[];
  status: WorkspaceStatus;
  collapsed: boolean;
  capabilities: SidebarGroupCapabilities;
  repoPath?: string;
  /** Set when `kind === "sessionGroup"`. Empty string for Ungrouped. */
  groupPath?: string;
  /** Registered Projects for this repo path, pinned or not. Repo groups only. */
  registeredProjects: ProjectInfo[];
  pinned: boolean;
  /** Pinned with no live workspace. */
  pinnedEmpty: boolean;
  /** Rows that render without a header of their own: a lone Ungrouped, or a Repository's Ungrouped or Group named
   *  after it. Never collapsed, since it has no header to expand it. */
  headerless?: boolean;
}

function isSyntheticRepoGroup(id: string): boolean {
  return id === MULTI_REPO_GROUP_ID || id === SCRATCH_GROUP_ID;
}

// Synthetic Multi-repo and Scratch buckets keep the wizard create action.
export function repoGroupToSidebarGroup(group: RepoGroup): SidebarGroup {
  const synthetic = isSyntheticRepoGroup(group.id);
  // An unpinned Project gets the plain Project marker and no sessionless header.
  const pinned = !synthetic && group.registeredProjects.some((p) => p.pinned);
  return {
    id: group.id,
    kind: "repo",
    displayName: group.displayName,
    remoteOwnerKey: group.remoteOwnerKey,
    workspaces: group.workspaces.map((workspace) => ({
      key: workspace.id,
      workspace,
    })),
    status: group.status,
    collapsed: group.collapsed,
    capabilities: { create: synthetic ? "generic" : "repo" },
    repoPath: group.repoPath,
    registeredProjects: synthetic ? [] : group.registeredProjects,
    pinned,
    pinnedEmpty: pinned && group.workspaces.length === 0,
  };
}

function normalizeGroupPath(path: string | null | undefined): string {
  const trimmed = (path ?? "").trim();
  if (trimmed === "") return "";
  // "feature" and "feature/" are the same group.
  return trimmed.replace(/^\/+|\/+$/g, "");
}

function groupDisplayName(path: string): string {
  if (path === "") return "Ungrouped";
  // Flat rendering shows the full path, since sibling groups can share a leaf name.
  return path.split("/").join(" / ");
}

/** How Group headers are ordered: by a path comparator, or by time for the Newest first and Last activity sorts. */
export type PathOrder = HeaderTimeSort | ((a: string, b: string) => number);

/** Orders Group paths as the TUI's tree under Newest first or Last activity: a Group before its descendants,
 *  siblings by the newest or latest-used session under them in `workspaces`, then by name. */
export function timePathComparator(
  workspaces: readonly Workspace[],
  sort: HeaderTimeSort = "newest",
): (a: string, b: string) => number {
  const members = new Map<string, SessionResponse[]>();
  for (const s of workspaces.flatMap((ws) => ws.sessions)) {
    const parts = normalizeGroupPath(s.group_path).split("/");
    for (let i = 1; i <= parts.length; i++) {
      const prefix = parts.slice(0, i).join("/");
      members.set(prefix, [...(members.get(prefix) ?? []), s]);
    }
  }
  const newest = new Map([...members].map(([path, sessions]) => [path, headerTimeMs(sessions, sort)] as const));
  return (a, b) => {
    const left = a.split("/");
    const right = b.split("/");
    for (let i = 0; i < Math.min(left.length, right.length); i++) {
      if (left[i] === right[i]) continue;
      const at = (parts: string[]) => newest.get(parts.slice(0, i + 1).join("/")) ?? Number.NEGATIVE_INFINITY;
      return descending(at(left), at(right)) || compareNames(left[i]!, right[i]!) || (left[i]! < right[i]! ? -1 : 1);
    }
    return left.length - right.length;
  };
}

// A rebuilt slice keeps the previous object while nothing in it changed, so memoized rows skip unrelated updates.
const groupSlices = new WeakMap<SessionResponse, Workspace>();
function sliceWorkspace(ws: Workspace, sessions: SessionResponse[], idleDecayWindowMs: number): Workspace {
  const next: Workspace = {
    ...ws,
    sessions,
    status: sessions.some((s) => isSessionActive(s, idleDecayWindowMs)) ? "active" : "idle",
  };
  const prev = groupSlices.get(sessions[0]!);
  const keys = Object.keys(next) as (keyof Workspace)[];
  const same =
    prev !== undefined &&
    keys.length === Object.keys(prev).length &&
    keys.every((k) =>
      k === "sessions"
        ? prev.sessions.length === sessions.length && prev.sessions.every((row, i) => row === sessions[i])
        : k === "agents"
          ? prev.agents.length === next.agents.length && prev.agents.every((a, i) => a === next.agents[i])
          : prev[k] === next[k],
    );
  const out = same ? prev : next;
  groupSlices.set(sessions[0]!, out);
  return out;
}

// Split workspaces by per-session `group_path`; a workspace spanning groups appears once per group.
export function buildSessionGroups(
  workspaces: Workspace[],
  opts: {
    idleDecayWindowMs: number;
    compareWorkspace: (a: Workspace, b: Workspace) => number;
    // `groupPath` is "" for Ungrouped, letting nested callers avoid the sentinel id.
    isCollapsed: (groupId: string, groupPath: string) => boolean;
    /** Every session in Ungrouped, whatever its Group. */
    ungrouped?: boolean;
    /** Orders Group paths; name order when absent. */
    comparePaths?: PathOrder;
  },
): SidebarGroup[] {
  const { compareWorkspace } = opts;
  const comparePaths =
    typeof opts.comparePaths === "string" ? timePathComparator(workspaces, opts.comparePaths) : opts.comparePaths;
  const byGroup = new Map<string, SidebarWorkspaceView[]>();
  const order: string[] = [];

  for (const ws of workspaces) {
    const sessionsByGroup = new Map<string, SessionResponse[]>();
    for (const session of ws.sessions) {
      const gp = opts.ungrouped ? "" : normalizeGroupPath(session.group_path);
      const existing = sessionsByGroup.get(gp);
      if (existing) existing.push(session);
      else sessionsByGroup.set(gp, [session]);
    }

    for (const [gp, sessions] of sessionsByGroup) {
      const sliced = sliceWorkspace(ws, sessions, opts.idleDecayWindowMs);
      const view: SidebarWorkspaceView = {
        key: `${gp}::${ws.id}`,
        workspace: sliced,
      };
      const bucket = byGroup.get(gp);
      if (bucket) {
        bucket.push(view);
      } else {
        byGroup.set(gp, [view]);
        order.push(gp);
      }
    }
  }

  const groups: SidebarGroup[] = [];
  for (const gp of order) {
    const views = byGroup.get(gp)!;
    views.sort((a, b) => compareWorkspace(a.workspace, b.workspace));
    const id = gp === "" ? UNGROUPED_GROUP_ID : gp;
    const hasActive = views.some((v) => v.workspace.status === "active");
    groups.push({
      id,
      kind: "sessionGroup",
      displayName: groupDisplayName(gp),
      remoteOwnerKey: null,
      workspaces: nestChildRows(views),
      status: hasActive ? "active" : "idle",
      collapsed: opts.isCollapsed(id, gp),
      capabilities: { create: "generic" },
      groupPath: gp,
      registeredProjects: [],
      pinned: false,
      pinnedEmpty: false,
    });
  }

  groups.sort((a, b) => {
    // Ungrouped rows lead, as the TUI's tree puts them first.
    if (a.id === UNGROUPED_GROUP_ID) return -1;
    if (b.id === UNGROUPED_GROUP_ID) return 1;
    return comparePaths ? comparePaths(a.groupPath!, b.groupPath!) : compareNames(a.displayName, b.displayName);
  });

  // With no other Group to tell it apart from, Ungrouped needs no header.
  const live = groups.filter(sidebarGroupHasLiveWorkspace);
  if (live.length === 1 && live[0]!.id === UNGROUPED_GROUP_ID) {
    return groups.map((g) => (g.id === UNGROUPED_GROUP_ID ? { ...g, headerless: true, collapsed: false } : g));
  }
  return groups;
}

export function sidebarGroupHasLiveWorkspace(group: SidebarGroup): boolean {
  return group.workspaces.some((v) => !workspaceIsSunk(v.workspace));
}

// A pinned-but-empty project still renders its header.
export function sidebarGroupShouldRender(group: SidebarGroup): boolean {
  return group.pinnedEmpty || sidebarGroupHasLiveWorkspace(group);
}

// Workspaces whose primary session (`sessions[0]`, the triage target) is not archived.
export function archivableWorkspaces(group: SidebarGroup): Workspace[] {
  return group.workspaces
    .map((v) => v.workspace)
    .filter((ws) => {
      const primary = ws.sessions[0];
      return primary != null && primary.archived_at == null;
    });
}

// A Repository header with its workspaces split into the user's Groups. Ungrouped rows, and a Group named after its
// repository, render straight under the header, as in the TUI, which also keeps Scratch sessions out of Groups.
export interface NestedSidebarGroup {
  repo: SidebarGroup;
  subgroups: SidebarGroup[];
}

export function buildNestedSidebarGroups(
  repoGroups: RepoGroup[],
  opts: {
    idleDecayWindowMs: number;
    compareWorkspace: (a: Workspace, b: Workspace) => number;
    isSubgroupCollapsed: (repoId: string, groupPath: string) => boolean;
    comparePaths?: PathOrder;
  },
): NestedSidebarGroup[] {
  return repoGroups.map((repoGroup) => {
    const repo = repoGroupToSidebarGroup(repoGroup);
    const subgroups = buildSessionGroups(repoGroup.workspaces, {
      ungrouped: repoGroup.id === SCRATCH_GROUP_ID,
      idleDecayWindowMs: opts.idleDecayWindowMs,
      compareWorkspace: opts.compareWorkspace,
      comparePaths: opts.comparePaths,
      isCollapsed: (_groupId, groupPath) => opts.isSubgroupCollapsed(repo.id, groupPath),
    }).map((sg) =>
      sg.id === UNGROUPED_GROUP_ID || sg.groupPath === repo.displayName
        ? { ...sg, headerless: true, collapsed: false }
        : sg,
    );
    // Headerless rows lead, matching the render order that selection ranges and keyboard navigation follow.
    const headerless = subgroups.filter((sg) => sg.headerless);
    return { repo, subgroups: [...headerless, ...subgroups.filter((sg) => !sg.headerless)] };
  });
}

export function nestedSidebarGroupHasLiveWorkspace(group: NestedSidebarGroup): boolean {
  return group.subgroups.some(sidebarGroupHasLiveWorkspace);
}

export function nestedSidebarGroupShouldRender(group: NestedSidebarGroup): boolean {
  return group.repo.pinnedEmpty || group.subgroups.some(sidebarGroupShouldRender);
}
