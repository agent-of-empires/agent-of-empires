import type { RepoGroup, SessionResponse, Workspace } from "./types";
import { compareSortValues, type PluginSortValue } from "./pluginUi";
import type { SidebarSort } from "./sidebarView";

function epochOr(ts: string | null | undefined): number {
  if (!ts) return Number.NEGATIVE_INFINITY;
  const n = Date.parse(ts);
  return Number.isFinite(n) ? n : Number.NEGATIVE_INFINITY;
}

/** A session's latest use in epoch ms: accessed, went idle or created. */
export function sessionActivityMs(s: SessionResponse): number {
  return Math.max(
    epochOr(s.last_accessed_at),
    epochOr(s.last_idle_at),
    epochOr(s.idle_entered_at),
    epochOr(s.created_at),
  );
}

/** The session used last; on a tie, the first one. */
export function latestSession(sessions: readonly SessionResponse[]): SessionResponse | undefined {
  let latest = sessions[0];
  for (const s of sessions) if (latest && sessionActivityMs(s) > sessionActivityMs(latest)) latest = s;
  return latest;
}

/** Added per tier to a session's time, so a higher tier outranks every lower one under Last activity. */
const TIER_LIFT_MS = 1e14;

/** Archived, ignored, snoozed or trashed: the session asked to be left alone. */
export function isDismissed(s: SessionResponse): boolean {
  return s.archived_at != null || s.ignored_at != null || s.snoozed_until != null || s.trashed_at != null;
}

/** The Last activity tier of a session: 2 waiting on a question, 1 running, 0 the rest and every dismissed one. */
export function sessionTier(s: SessionResponse): number {
  if (isDismissed(s)) return 0;
  return s.status === "Waiting" ? 2 : s.status === "Running" ? 1 : 0;
}

/** The Last activity sort key of a session: its tier, then latest use. */
export function sessionRankMs(s: SessionResponse): number {
  return sessionActivityMs(s) + sessionTier(s) * TIER_LIFT_MS;
}

/** The best `sessionRankMs` among a workspace's live sessions, as its header would rank it. */
export function workspaceRankMs(ws: Workspace): number {
  return headerTimeMs(ws.sessions, "last_activity");
}

/** Latest activity in epoch ms; `Number.NEGATIVE_INFINITY` when no timestamp parses. */
export function workspaceLastActivityMs(ws: Workspace): number {
  let best = Number.NEGATIVE_INFINITY;
  for (const s of ws.sessions) best = Math.max(best, sessionActivityMs(s));
  return best;
}

export function repoGroupLastActivityMs(workspaces: readonly Workspace[]): number {
  let best = Number.NEGATIVE_INFINITY;
  for (const ws of workspaces) {
    const m = workspaceLastActivityMs(ws);
    if (m > best) best = m;
  }
  return best;
}

export function workspaceIsPinned(ws: Workspace): boolean {
  return ws.sessions.some((s) => s.pinned_at != null);
}

/** The row title the sidebar shows, which the Name sort orders by. */
export function workspaceLabel(ws: Workspace): string {
  const title = ws.sessions[0]?.title.trim() ?? "";
  return (ws.sessions.length === 1 ? title || ws.branch : ws.branch || title) || "default";
}

/** Newest session creation in epoch ms; a header never moved by hand sorts by it. */
export function workspacesNewestMs(workspaces: readonly Workspace[]): number {
  let best = Number.NEGATIVE_INFINITY;
  for (const ws of workspaces) for (const s of ws.sessions) best = Math.max(best, epochOr(s.created_at));
  return best;
}

/** The time a header sorts by under a time-based sort: creation under Newest first, latest use under Last activity, with waiting then running sessions first. */
export type HeaderTimeSort = "newest" | "last_activity";

/** Newest creation, or latest activity under Last activity, among sessions neither archived nor trashed, which
 *  orders headers as the TUI does; a header with none sorts last. */
export function headerTimeMs(sessions: Iterable<SessionResponse>, sort: HeaderTimeSort = "newest"): number {
  let best = Number.NEGATIVE_INFINITY;
  for (const s of sessions) {
    if (s.archived_at == null && s.trashed_at == null) {
      best = Math.max(best, sort === "last_activity" ? sessionRankMs(s) : epochOr(s.created_at));
    }
  }
  return best;
}

/** Larger first; two missing values tie. */
export const descending = (a: number, b: number) => (a === b ? 0 : a > b ? -1 : 1);

/** Tier, then waiting before running before the rest, then the most recently used, then id. */
export function compareWorkspacesByLastActivity(a: Workspace, b: Workspace): number {
  return (
    workspaceTriageTier(a) - workspaceTriageTier(b) ||
    descending(workspaceRankMs(a), workspaceRankMs(b)) ||
    a.id.localeCompare(b.id)
  );
}

/** Tier, then newest session first, then id. */
export function compareWorkspacesByNewest(a: Workspace, b: Workspace): number {
  return (
    workspaceTriageTier(a) - workspaceTriageTier(b) ||
    descending(workspacesNewestMs([a]), workspacesNewestMs([b])) ||
    a.id.localeCompare(b.id)
  );
}

export const compareNames = (a: string, b: string) => a.toLowerCase().localeCompare(b.toLowerCase());

/** Tier, then A to Z by title ignoring case, then id. */
export function compareWorkspacesByName(a: Workspace, b: Workspace): number {
  return (
    workspaceTriageTier(a) - workspaceTriageTier(b) ||
    compareNames(workspaceLabel(a), workspaceLabel(b)) ||
    a.id.localeCompare(b.id)
  );
}

/** Tier, then the shared Custom order. A workspace the order does not list yet sits on top, newest first, as the
 *  Daemon places it. */
export function compareWorkspacesByCustomOrder(order: readonly string[]): (a: Workspace, b: Workspace) => number {
  const rank = new Map(order.map((id, i) => [id, i] as const));
  return (a, b) => {
    const tier = workspaceTriageTier(a) - workspaceTriageTier(b);
    if (tier !== 0) return tier;
    const ar = rank.get(a.id);
    const br = rank.get(b.id);
    if (ar === undefined || br === undefined) {
      if (ar !== br) return ar === undefined ? -1 : 1;
      return workspacesNewestMs([b]) - workspacesNewestMs([a]) || a.id.localeCompare(b.id);
    }
    return ar - br;
  };
}

/** Every session archived or snoozed; one live session keeps the workspace out of the footer. Ignored rows stay in the live list: they are not archived. */
export function workspaceIsSunk(ws: Workspace): boolean {
  if (ws.sessions.length === 0) return false;
  return ws.sessions.every((s) => s.archived_at != null || s.snoozed_until != null || s.trashed_at != null);
}

/** Not sunk, and every session that is not archived, snoozed or trashed is hidden: the row lists in the Hidden
 *  section. A sidebar row never mixes hidden and visible Sessions: `buildSessionGroups` splits them. */
export function workspaceIsHidden(ws: Workspace): boolean {
  const live = ws.sessions.filter((s) => s.archived_at == null && s.snoozed_until == null && s.trashed_at == null);
  return live.length > 0 && live.every((s) => s.hidden === true);
}

/** Neither sunk nor hidden: the row lists under its header. */
export function workspaceIsListed(ws: Workspace): boolean {
  return !workspaceIsSunk(ws) && !workspaceIsHidden(ws);
}

/** Every session trashed. */
export function workspaceIsTrashed(ws: Workspace): boolean {
  if (ws.sessions.length === 0) return false;
  return ws.sessions.every((s) => s.trashed_at != null);
}

export function workspaceTrashedAtMs(ws: Workspace): number {
  let max = 0;
  for (const s of ws.sessions) {
    if (s.trashed_at == null) continue;
    const t = new Date(s.trashed_at).getTime();
    if (t > max) max = t;
  }
  return max;
}

/** Hides a group header whose workspaces all sank into the footer. */
export function repoGroupHasLiveWorkspace(group: RepoGroup): boolean {
  return group.workspaces.some((ws) => !workspaceIsSunk(ws));
}

/** 0 pinned, 1 live, 2 sunk. The server clears sink fields on pin, so any pinned session wins. */
export function workspaceTriageTier(ws: Workspace): 0 | 1 | 2 {
  if (workspaceIsPinned(ws)) return 0;
  if (workspaceIsSunk(ws)) return 2;
  return 1;
}

/** Snooze timestamps within 2 minutes match, absorbing client/server clock skew. */
export function snoozeTimestampCloseEnough(aIso: string, bIso: string): boolean {
  const a = Date.parse(aIso);
  const b = Date.parse(bIso);
  if (!Number.isFinite(a) || !Number.isFinite(b)) return aIso === bIso;
  return Math.abs(a - b) <= 2 * 60_000;
}

/** Optimistic override: `undefined` falls through, `null` means unsnoozed, a string means snoozed until then. */
export function resolveEffectiveSnoozedUntil(
  optimistic: string | null | undefined,
  serverValue: string | null | undefined,
): string | null | undefined {
  if (optimistic === undefined) return serverValue;
  return optimistic;
}

/** The server keeps pinned/archived/snoozed mutually exclusive. */
export type TriageState = "live" | "pinned" | "archived" | "snoozed";

/** If an aggregate surfaces several states: pinned > archived > snoozed > live. */
export interface TriageMenuShape {
  showPin: boolean;
  showUnpin: boolean;
  showArchive: boolean;
  showUnarchive: boolean;
  showSnooze: boolean;
  showUnsnooze: boolean;
}

export function triageStateOf(input: { isPinned: boolean; isArchived: boolean; isSnoozed: boolean }): TriageState {
  if (input.isPinned) return "pinned";
  if (input.isArchived) return "archived";
  if (input.isSnoozed) return "snoozed";
  return "live";
}

export function triageMenuShape(state: TriageState): TriageMenuShape {
  switch (state) {
    case "pinned":
      // Archiving or snoozing a pinned session is valid (the backend clears the pin), matching the TUI.
      return {
        showPin: false,
        showUnpin: true,
        showArchive: true,
        showUnarchive: false,
        showSnooze: true,
        showUnsnooze: false,
      };
    case "archived":
      return {
        showPin: false,
        showUnpin: false,
        showArchive: false,
        showUnarchive: true,
        showSnooze: false,
        showUnsnooze: false,
      };
    case "snoozed":
      return {
        showPin: false,
        showUnpin: false,
        showArchive: false,
        showUnarchive: false,
        showSnooze: false,
        showUnsnooze: true,
      };
    case "live":
      return {
        showPin: true,
        showUnpin: false,
        showArchive: true,
        showUnarchive: false,
        showSnooze: true,
        showUnsnooze: false,
      };
  }
}

/** Whether a Session counts as Unread in the Filter menu while the indicator is on: a live status outranks the dot,
 *  and an archived or snoozed Session is not Unread. */
export function showsUnread(s: SessionResponse): boolean {
  return (
    s.unread === true &&
    (s.status === "Idle" || s.status === "Unknown") &&
    s.archived_at == null &&
    s.snoozed_until == null
  );
}

/** A live session that is Waiting, in Error, flagged urgent, carries a plugin danger/warn tone, or, with
 *  `unreadCounts` (the unread indicator on), finished unseen. Matches the TUI's `Instance::needs_you`. */
export function sessionNeedsAttention(
  s: SessionResponse,
  pluginAttention?: ReadonlySet<string>,
  unreadCounts = false,
): boolean {
  if (isDismissed(s)) {
    return false;
  }
  return (
    s.status === "Waiting" ||
    s.status === "Error" ||
    s.urgent === true ||
    pluginAttention?.has(s.id) === true ||
    (unreadCounts && s.unread === true)
  );
}

/** Needs you outside the Hidden section: what the needs-you badges and the Needs you filter count. */
export function sessionNeedsYou(
  s: SessionResponse,
  pluginAttention?: ReadonlySet<string>,
  unreadCounts = false,
): boolean {
  return s.hidden !== true && sessionNeedsAttention(s, pluginAttention, unreadCounts);
}

export function workspaceAttentionCount(
  ws: Workspace,
  pluginAttention?: ReadonlySet<string>,
  unreadCounts = false,
): number {
  let n = 0;
  for (const s of ws.sessions) {
    if (sessionNeedsAttention(s, pluginAttention, unreadCounts)) n += 1;
  }
  return n;
}

/** The Waiting Sessions among those `workspaceAttentionCount` counts. */
export function workspaceWaitingCount(ws: Workspace): number {
  return ws.sessions.filter((s) => s.status === "Waiting" && sessionNeedsAttention(s)).length;
}

/** The Error Sessions among those `workspaceAttentionCount` counts. */
export function workspaceErrorCount(ws: Workspace): number {
  return ws.sessions.filter((s) => s.status === "Error" && sessionNeedsAttention(s)).length;
}

/** A Group error pill's tooltip and name. */
export function errorCountText(errors: number): string {
  return errors === 1 ? "1 Session has an error" : `${errors} Sessions have errors`;
}

/** The unread Sessions a header counts when the unread indicator is on; hidden and dismissed rows stay out. */
export function workspaceUnreadCount(ws: Workspace, unreadCounts = true): number {
  if (!unreadCounts) return 0;
  return ws.sessions.filter((s) => s.unread === true && s.hidden !== true && !isDismissed(s)).length;
}

/** The Waiting Sessions among those `workspaceUnreadCount` counts. */
export function workspaceUnreadWaitingCount(ws: Workspace, unreadCounts = true): number {
  if (!unreadCounts) return 0;
  return ws.sessions.filter((s) => s.unread === true && s.hidden !== true && !isDismissed(s) && s.status === "Waiting")
    .length;
}

/** A Group's count pill says how many Sessions are unread, and how many of those need you. */
export function groupCountText(unread: number, waiting: number): string {
  if (waiting === 0) return `${unread} unread`;
  return `${unread} unread, ${waiting} ${waiting === 1 ? "needs" : "need"} you`;
}

/** Plugin sort direction plus `session_id -> sort_value`, built at the component boundary. */
export interface PluginSortContext {
  direction: "asc" | "desc";
  values: Map<string, PluginSortValue>;
}

/** The best value for the direction; `undefined` when no session has one, so the workspace sinks. */
export function workspacePluginSortValue(ws: Workspace, ctx: PluginSortContext): PluginSortValue | undefined {
  let best: PluginSortValue | undefined;
  for (const s of ws.sessions) {
    const v = ctx.values.get(s.id);
    if (v === undefined) continue;
    if (best === undefined || compareSortValues(v, best, ctx.direction) < 0) best = v;
  }
  return best;
}

export function repoGroupPluginSortValue(
  workspaces: readonly Workspace[],
  ctx: PluginSortContext,
): PluginSortValue | undefined {
  let best: PluginSortValue | undefined;
  for (const ws of workspaces) {
    const v = workspacePluginSortValue(ws, ctx);
    if (v === undefined) continue;
    if (best === undefined || compareSortValues(v, best, ctx.direction) < 0) best = v;
  }
  return best;
}

/** Tier, best plugin value (unvalued sink), last activity, then id. */
export function compareWorkspacesByPluginSort(ctx: PluginSortContext): (a: Workspace, b: Workspace) => number {
  return (a, b) => {
    const aTier = workspaceTriageTier(a);
    const bTier = workspaceTriageTier(b);
    if (aTier !== bTier) return aTier - bTier;
    const cmp = compareSortValues(workspacePluginSortValue(a, ctx), workspacePluginSortValue(b, ctx), ctx.direction);
    if (cmp !== 0) return cmp;
    const aMs = workspaceLastActivityMs(a);
    const bMs = workspaceLastActivityMs(b);
    if (aMs < bMs) return 1;
    if (aMs > bMs) return -1;
    return a.id.localeCompare(b.id);
  };
}

/** Row order inside every header: an active plugin sort, else the shared sort. */
export function workspaceComparator(
  sort: SidebarSort,
  customOrder: readonly string[],
  pluginSort?: PluginSortContext,
): (a: Workspace, b: Workspace) => number {
  if (pluginSort) return compareWorkspacesByPluginSort(pluginSort);
  if (sort === "name") return compareWorkspacesByName;
  if (sort === "newest") return compareWorkspacesByNewest;
  if (sort === "last_activity") return compareWorkspacesByLastActivity;
  return compareWorkspacesByCustomOrder(customOrder);
}
