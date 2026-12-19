import type { SessionResponse, SessionStatus, Workspace } from "../../lib/types";
import { getStatusTextClass, isSessionActive } from "../../lib/session";
import { workspaceAttentionCount, workspaceLabel, workspaceWaitingCount } from "../../lib/sidebarSort";
import {
  effectiveArchivedOf,
  effectivePinnedOf,
  effectiveSnoozedUntilOf,
  effectiveUnreadOf,
  type OptimisticTriage,
} from "../../lib/sidebarOptimistic";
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
      status: running.status,
      createdAt: running.created_at,
      idleEnteredAt: running.idle_entered_at ?? null,
      dormant: running.dormant,
    };
  }
  const error = ws.sessions.find((s) => s.status === "Error");
  if (error)
    return { status: "Error" as SessionStatus, createdAt: error.created_at, idleEnteredAt: null, dormant: false };
  const first = ws.sessions[0];
  return {
    status: first?.status ?? ("Unknown" as SessionStatus),
    createdAt: first?.created_at ?? null,
    idleEnteredAt: first?.idle_entered_at ?? null,
    dormant: first?.dormant ?? false,
  };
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
    effectivePinned: effectivePinnedOf(optimistic, isPinned),
    effectiveArchived,
    effectiveSnoozedUntil,
    effectiveSnoozed: effectiveSnoozedUntil != null,
    effectiveUnread,
    // The unread dot replaces only a resting glyph; live status outranks it.
    showUnreadGlyph: isUnread && (status === "Idle" || status === "Unknown"),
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
