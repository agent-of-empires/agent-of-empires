import type { SessionResponse, SessionStatus, SubagentSummary, Workspace } from "../../lib/types";
import { getStatusTextClass, isSessionActive } from "../../lib/session";
import { workspaceAttentionCount, workspaceLabel, workspaceWaitingCount } from "../../lib/sidebarSort";
import {
  effectiveArchivedOf,
  effectivePinnedOf,
  effectiveSnoozedUntilOf,
  effectiveUnreadOf,
  type OptimisticTriage,
} from "../../lib/sidebarOptimistic";
import { sessionWorkspace } from "../../lib/sessionWorkspace";
import { resolveActionTargets } from "./sessionActionTargets";

export type NotifyPreset = "off" | "default" | "all";

/** A Session's associated suggestion record as an openable http(s) link. */
export function suggestionSourceLink(session: SessionResponse | undefined) {
  const suggestion = session?.suggestion;
  const url = suggestion?.source_url;
  if (!suggestion || !url || !/^https?:\/\//i.test(url)) return null;
  const provider = suggestion.provider_name?.trim() || suggestion.provider_id || "source";
  return { url, provider };
}

/** Mixed per-event overrides read as "default", which resets them cleanly when picked. */
export function detectNotifyPreset(values: (boolean | null | undefined)[]): NotifyPreset {
  if (values.every((v) => v === false)) return "off";
  if (values.every((v) => v === true)) return "all";
  return "default";
}

/** Status shown for a workspace: its first live session, else its first errored one, else its first. */
export function bestSession(ws: Workspace, idleDecayWindowMs: number) {
  const running = ws.sessions.find((s) => isSessionActive(s, idleDecayWindowMs));
  if (running) {
    return {
      sessionId: running.id,
      status: running.status,
      createdAt: running.created_at,
      idleEnteredAt: running.idle_entered_at ?? null,
      dormant: running.dormant,
    };
  }
  const error = ws.sessions.find((s) => s.status === "Error");
  if (error)
    return {
      sessionId: error.id,
      status: "Error" as SessionStatus,
      createdAt: error.created_at,
      idleEnteredAt: null,
      dormant: false,
    };
  const first = ws.sessions[0];
  return {
    sessionId: first?.id,
    status: first?.status ?? ("Unknown" as SessionStatus),
    createdAt: first?.created_at ?? null,
    idleEnteredAt: first?.idle_entered_at ?? null,
    dormant: first?.dormant ?? false,
  };
}

export interface SubagentGroup {
  sessionId: string;
  /** What the session's own expanded row shows; null when the row holds one session. */
  label: string | null;
  shown: SubagentSummary[];
  /** That session's working subagents left out of `shown`. */
  hidden: number;
}

/** Subagent rows for a row, grouped by session in row order. Each session keeps the daemon's order, and the
 *  `cap` rows are filled round-robin across sessions in row order, so every session shows one before any shows two. */
export function rowSubagentGroups(workspace: Workspace, cap = 5): SubagentGroup[] {
  const many = workspace.sessions.length > 1;
  const groups = workspace.sessions
    .filter((s) => (s.subagents?.length ?? 0) > 0)
    .map((s) => ({
      session: s,
      group: {
        sessionId: s.id,
        label: many ? workspaceLabel(sessionWorkspace(workspace, s)) : null,
        shown: [] as SubagentSummary[],
        hidden: 0,
      },
    }));
  for (let round = 0, left = cap; left > 0; round++) {
    const picks = groups.flatMap(({ session, group }) => {
      const child = session.subagents?.[round];
      return child ? [{ group, child }] : [];
    });
    if (picks.length === 0) break;
    for (const { group, child } of picks.slice(0, left)) group.shown.push(child);
    left -= Math.min(left, picks.length);
  }
  return groups.map(({ session, group }) => ({
    ...group,
    hidden: Math.max(0, (session.subagents_total ?? session.subagents?.length ?? 0) - group.shown.length),
  }));
}

/** Everything a sidebar row renders or gates on, derived from the workspace plus its optimistic overlay. */
export function deriveRowModel(
  workspace: Workspace,
  optimistic: OptimisticTriage,
  {
    idleDecayWindowMs,
    isActive,
    unreadIndicatorEnabled,
    pluginAttention,
  }: {
    idleDecayWindowMs: number;
    isActive: boolean;
    unreadIndicatorEnabled: boolean;
    pluginAttention: ReadonlySet<string>;
  },
) {
  const best = bestSession(workspace, idleDecayWindowMs);
  const { sessions } = workspace;
  const firstSession = sessions[0];
  const runningSession = sessions.find((s) => isSessionActive(s, idleDecayWindowMs));
  const sessionTitle = firstSession?.title.trim() ?? "";
  const branchLabel = workspace.branch ?? null;
  const label = workspaceLabel(workspace);
  const isPinned = sessions.some((s) => s.pinned_at != null);
  const isArchived = sessions.some((s) => s.archived_at != null);
  const snoozedUntil = sessions.find((s) => s.snoozed_until)?.snoozed_until ?? null;
  const effectiveSnoozedUntil = effectiveSnoozedUntilOf(optimistic, snoozedUntil);
  const effectiveArchived = effectiveArchivedOf(optimistic, isArchived);
  const effectiveUnread = effectiveUnreadOf(
    optimistic,
    sessions.some((s) => s.unread === true),
  );
  const effectivePinned = effectivePinnedOf(optimistic, isPinned);
  // The row counts as unused once every Session in it does, from the last one used.
  const unusedStarts = sessions.flatMap((s) => (s.unused_since ? [Date.parse(s.unused_since)] : []));
  const isUnused =
    unusedStarts.length > 0 &&
    unusedStarts.length === sessions.length &&
    !effectivePinned &&
    !effectiveArchived &&
    effectiveSnoozedUntil == null;
  // The open row and sunk rows hide the marker; the stored flag survives for when they resurface.
  const isUnread =
    unreadIndicatorEnabled && effectiveUnread && !isActive && !effectiveArchived && effectiveSnoozedUntil == null;
  const status = best.status;
  const needsAttention = workspaceAttentionCount(workspace, pluginAttention) > 0;
  // The same Session `bestSession` takes its Error status from.
  const errorSession = status === "Error" ? sessions.find((s) => s.status === "Error") : undefined;
  const sourceLink = sessions.map(suggestionSourceLink).find((link) => link != null) ?? null;
  return {
    ...best,
    lastError: errorSession?.last_error ?? null,
    structuredError: errorSession?.view === "structured",
    firstSession,
    subagentGroups: rowSubagentGroups(workspace),
    runningSession,
    navigationSession: runningSession ?? firstSession,
    sourceLink,
    actionTargets: resolveActionTargets(sessions, optimistic),
    sessionCount: sessions.length,
    sessionId: firstSession?.id,
    sessionTitle,
    branchLabel,
    label,
    newSessionRepoPath: firstSession?.main_repo_path || firstSession?.project_path || null,
    textClass: getStatusTextClass(
      { status, idle_entered_at: best.idleEnteredAt, dormant: best.dormant },
      idleDecayWindowMs,
    ),
    isPinned,
    isArchived,
    effectivePinned,
    unusedDays: isUnused ? Math.floor((Date.now() - Math.max(...unusedStarts)) / 86_400_000) : null,
    effectiveArchived,
    effectiveSnoozedUntil,
    effectiveSnoozed: effectiveSnoozedUntil != null,
    effectiveUnread,
    // The unread dot sits in its own gutter; the glyph and status word still show.
    isUnread,
    activity:
      ((sessions.find((s) => s.id === best.sessionId) ?? runningSession ?? firstSession)?.activity ?? "").trim() ||
      null,
    needsAttention,
    // Any of its Sessions, as the group's waiting count has it; `status` names only one.
    hasWaiting: workspaceWaitingCount(workspace) > 0,
    attentionHint:
      status === "Waiting"
        ? "waiting for you"
        : status === "Error"
          ? "needs attention (error)"
          : "needs your attention",
    isDeleting: status === "Deleting",
    notifyPreset: detectNotifyPreset([
      firstSession?.notify_on_waiting,
      firstSession?.notify_on_idle,
      firstSession?.notify_on_error,
    ]),
    // Moving the worktree is only safe for a managed, stopped, untied session.
    canEditWorkdir:
      !!firstSession?.has_managed_worktree &&
      !firstSession?.tie_workdir_to_name &&
      !runningSession &&
      !!firstSession?.id,
    // Mirrors the refusals in `attach_project::plan`; Running/Waiting are decided server-side.
    canAddProject:
      !!firstSession?.profile &&
      !firstSession.scratch &&
      !firstSession?.archived_at &&
      !firstSession?.trashed_at &&
      firstSession?.status !== "Creating" &&
      firstSession?.status !== "Deleting",
  };
}

export type RowModel = ReturnType<typeof deriveRowModel>;
