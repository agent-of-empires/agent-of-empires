import { Fragment, useEffect, useMemo, useState, type ReactNode } from "react";
import { Archive, ExternalLink, Hourglass, Moon, Pencil, Sparkles, WrenchOff } from "lucide-react";
import type { ContextResumeAvailability, SessionResponse, SubagentSummary, Workspace } from "../../lib/types";
import { useHasDraftForSessions } from "../../lib/acpDrafts";
import { useQueuedCounts } from "../../hooks/useAcpQueueCount";
import { useAgentDisplayNames } from "../../lib/agentDisplayName";
import { sessionRecordLinks } from "../../lib/pluginUi";
import { usePluginUiEntries } from "../../lib/pluginUiContext";
import { summarizeRateLimits } from "../../lib/rateLimitSummary";
import { computeSessionRowTag, useSessionRowTagMode } from "../../lib/sessionRowTag";
import { FoldChevron } from "../icons";
import { PluginRowLine } from "../plugin/PluginSlots";
import { contextResumeBadgeTitle } from "./contextResume";
import { workspaceQueuedReason } from "./sessionQueuedReason";
import { formatDurationSecondsShort, formatSnoozeRemainingShort, subagentSummaryId } from "./format";
import type { RowModel, SubagentGroup } from "./rowModel";

const CHIP = "inline-flex shrink-0 items-center rounded border px-1 py-0 md:text-meta max-md:text-[12px]";
const MUTED = "border-surface-700/40 bg-surface-800/40 font-mono font-medium text-text-dim";
const AMBER = "border-amber-700/40 bg-amber-950/30 font-medium text-amber-300";

function Chip({
  title,
  label,
  className,
  children,
}: {
  title: string;
  label: string;
  className: string;
  children: ReactNode;
}) {
  return (
    <span title={title} aria-label={label} className={className}>
      {children}
    </span>
  );
}

const Pulse = () => <span className="inline-block h-1.5 w-1.5 animate-pulse rounded-full bg-amber-400/80" />;

function ContextResumeBadge({
  availability,
  structured,
}: {
  availability: ContextResumeAvailability | undefined;
  structured: boolean;
}) {
  const title = contextResumeBadgeTitle(availability, structured);
  if (!title) return null;
  return (
    <span
      title={title}
      className={`${CHIP} border-status-warning/40 bg-status-warning/10 font-mono font-medium text-text-primary`}
    >
      ctx:no
    </span>
  );
}

/** Ticks once a second until the wake time, then reads "waking…" until the next poll clears it. */
function WakeupCountdown({ wakeAt, reason }: { wakeAt: string; reason: string | null | undefined }) {
  const targetMs = Date.parse(wakeAt);
  const [now, setNow] = useState(() => Date.now());
  const elapsed = !Number.isFinite(targetMs) || targetMs <= now;
  useEffect(() => {
    if (elapsed) return;
    const id = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(id);
  }, [elapsed]);
  if (!Number.isFinite(targetMs)) return null;
  const remaining = Math.max(0, Math.floor((targetMs - now) / 1000));
  const label = elapsed ? "waking…" : `in ${formatDurationSecondsShort(remaining)}`;
  return (
    <Chip
      title={reason ? `Scheduled wakeup: ${reason}` : "Scheduled wakeup"}
      label={`Scheduled wakeup ${label}`}
      className={`${CHIP} gap-0.5 border-sky-700/40 bg-sky-950/30 font-medium text-sky-300`}
    >
      <span aria-hidden="true">⏰</span>
      {label}
    </Chip>
  );
}

function RateLimitBadge({ sessions }: { sessions: SessionResponse[] }) {
  const rateLimited = useMemo(() => summarizeRateLimits(sessions), [sessions]);
  if (!rateLimited) return null;
  const reset = rateLimited.resetsAt ? new Date(rateLimited.resetsAt) : null;
  const resetLabel =
    reset && !Number.isNaN(reset.getTime())
      ? reset.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })
      : null;
  const title = `Rate-limited${rateLimited.count > 1 ? ` (${rateLimited.count} sessions)` : ""}${resetLabel ? `; resets at ${resetLabel}` : ""}`;
  return (
    <Chip
      title={title}
      label={title}
      className={`${CHIP} gap-0.5 border-orange-700/40 bg-orange-950/30 font-mono font-medium text-orange-300`}
    >
      <Hourglass className="h-3 w-3" />
      {rateLimited.count > 1 && <span className="tabular-nums">{rateLimited.count}</span>}
      {resetLabel && <span>{resetLabel}</span>}
    </Chip>
  );
}

// Its own component so only rows with queued messages load the Agent names.
function QueuedChip({ sessions, counts, total }: { sessions: SessionResponse[]; counts: number[]; total: number }) {
  const agentName = useAgentDisplayNames();
  const why = workspaceQueuedReason(sessions, counts, agentName);
  const suffix = why ? ` · ${why}` : "";
  return (
    <Chip
      title={`${total} queued message${total === 1 ? "" : "s"}${suffix}`}
      label={`${total} queued${suffix}`}
      className={`${CHIP} border-sky-700/40 bg-sky-950/30 font-mono font-medium tabular-nums text-sky-300`}
    >
      {total}
    </Chip>
  );
}

/** Badges after the row label; hidden in the compact rail. */
export function RowTrailingBadges({ workspace, model }: { workspace: Workspace; model: RowModel }) {
  const { firstSession: first, effectiveArchived, effectiveSnoozedUntil } = model;
  const pluginEntries = usePluginUiEntries();
  const sourceLink =
    model.sourceLink && !sessionRecordLinks(pluginEntries, first?.id).some((link) => link.url === model.sourceLink?.url)
      ? model.sourceLink
      : null;
  const rowTag = computeSessionRowTag(workspace, useSessionRowTagMode(), model.label);
  const baseBranch = first?.base_branch ?? null;
  const sessionIds = useMemo(() => workspace.sessions.map((s) => s.id), [workspace.sessions]);
  const hasDraft = useHasDraftForSessions(sessionIds);
  const queuedCounts = useQueuedCounts(workspace.sessions);
  const queuedCount = queuedCounts.reduce((total, n) => total + n, 0);
  const worker = first?.view === "structured" ? first.acp_worker_state : undefined;
  // The Daemon reports a session's first worker start as `resuming` too.
  const starting = first?.acp_worker_start?.kind === "first_start";
  return (
    <>
      {rowTag && (
        <span
          data-testid="sidebar-session-row-tag"
          title={rowTag.kind === "branch" && baseBranch ? `${rowTag.title} (based on ${baseBranch})` : rowTag.title}
          className={`${CHIP} font-mono font-medium ${
            rowTag.kind === "branch"
              ? "border-brand-700/40 bg-brand-700/5 text-brand-300"
              : "border-surface-700/40 bg-surface-800/40 text-text-dim"
          }`}
        >
          [{rowTag.content}]
        </span>
      )}
      {sourceLink && (
        <a
          href={sourceLink.url}
          target="_blank"
          rel="noopener noreferrer"
          data-testid="sidebar-session-source-link"
          title={`Open in ${sourceLink.provider}`}
          aria-label={`Open in ${sourceLink.provider}`}
          onClick={(e) => e.stopPropagation()}
          className={`${CHIP} gap-0.5 border-sky-700/40 bg-sky-950/30 font-medium text-sky-300 hover:bg-sky-900/50 max-md:hidden`}
        >
          <ExternalLink aria-hidden="true" className="h-3 w-3" />
          <span className="hidden sm:inline">{sourceLink.provider}</span>
        </a>
      )}
      {hasDraft && (
        <span title="Unsent draft" aria-label="Unsent draft" className="inline-flex shrink-0">
          <Pencil className="h-3 w-3 text-amber-400/90" />
        </span>
      )}
      {queuedCount > 0 && <QueuedChip sessions={workspace.sessions} counts={queuedCounts} total={queuedCount} />}
      <RateLimitBadge sessions={workspace.sessions} />
      {workspace.sessions.some((s) => s.created_without_setup) && (
        // Visually hidden text, not aria-label: a generic span can't be named.
        <span title="Created without setup" className={`${CHIP} ${MUTED}`}>
          <WrenchOff aria-hidden="true" className="h-3 w-3" />
          <span className="sr-only">Created without setup</span>
        </span>
      )}
      {effectiveArchived && (
        <Chip title="Archived" label="Archived" className={`${CHIP} gap-0.5 ${MUTED}`}>
          <Archive className="h-3 w-3" />
          <span className="hidden sm:inline">archived</span>
        </Chip>
      )}
      {!effectiveArchived && effectiveSnoozedUntil && (
        <Chip
          title={`Snoozed until ${new Date(effectiveSnoozedUntil).toLocaleString()}`}
          label="Snoozed"
          className={`${CHIP} gap-0.5 ${MUTED}`}
        >
          <Moon className="h-3 w-3" />
          <span>{formatSnoozeRemainingShort(effectiveSnoozedUntil)}</span>
        </Chip>
      )}
      <ContextResumeBadge
        availability={model.navigationSession?.context_resume}
        structured={model.navigationSession?.view === "structured"}
      />
      {worker === "resuming" && (
        <Chip
          title={starting ? "Structured view worker is starting" : "Structured view worker is resuming"}
          label={starting ? "Starting" : "Resuming"}
          className={`${CHIP} gap-0.5 ${AMBER}`}
        >
          <Pulse />
          {starting ? "Starting" : "Resuming"}
        </Chip>
      )}
      {worker === "stopping" && (
        <Chip
          title="Structured view worker is stopping; it will not resume until the process has exited"
          label="Stopping"
          className={`${CHIP} gap-0.5 ${AMBER}`}
        >
          <Pulse />
          Stopping
        </Chip>
      )}
      {first?.smart_rename === "pending" && (
        <Chip
          title="Will auto-name this session from your first message"
          label="Will auto-name"
          className={`${CHIP} gap-0.5 ${MUTED}`}
        >
          <Sparkles className="h-3 w-3" />
          <span className="hidden sm:inline">Auto-name</span>
        </Chip>
      )}
      {first?.smart_rename === "running" && (
        <Chip title="Generating a name from your first message" label="Naming" className={`${CHIP} gap-0.5 ${AMBER}`}>
          <Pulse />
          Naming…
        </Chip>
      )}
      {first?.next_wakeup_at && <WakeupCountdown wakeAt={first.next_wakeup_at} reason={first.next_wakeup_reason} />}
      {first?.monitor_active && (
        <Chip
          title={first.monitor_description ? `Monitoring: ${first.monitor_description}` : "Monitoring a background job"}
          label={`Monitoring${first.monitor_description ? ` ${first.monitor_description}` : ""}`}
          className={`${CHIP} gap-0.5 border-violet-700/40 bg-violet-950/30 font-medium text-violet-300`}
        >
          <span aria-hidden="true">👁</span>
          monitoring
        </Chip>
      )}
    </>
  );
}

/** Toggles a worktree row's siblings open below it as their own full rows, instead of leaving them collapsed. */
export function GroupExpandToggle({
  count,
  expanded,
  onToggle,
}: {
  count: number;
  expanded: boolean;
  onToggle: () => void;
}) {
  if (count < 2) return null;
  return (
    <button
      type="button"
      onClick={(e) => {
        // Without preventDefault, the anchor's native href navigation still fires on this click.
        e.preventDefault();
        e.stopPropagation();
        onToggle();
      }}
      data-testid="sidebar-group-expand-toggle"
      aria-expanded={expanded}
      aria-label={`Sessions (${count})`}
      title={expanded ? "Collapse sessions" : `Show ${count} sessions`}
      className={`${CHIP} gap-0.5 ${MUTED} shrink-0 cursor-pointer hover:text-text-primary hover:bg-surface-700/50`}
    >
      <FoldChevron className={`h-3 w-3 transition-transform duration-75 ${expanded ? "" : "-rotate-90"}`} />
      {count}
    </button>
  );
}

function PlanProgressMini({ summary }: { summary: NonNullable<SessionResponse["plan_summary"]> }) {
  const pct = summary.total > 0 ? Math.min(100, Math.round((summary.completed / summary.total) * 100)) : 0;
  const steps = `Plan progress: ${summary.completed} of ${summary.total} steps`;
  return (
    <div className="mt-1 flex items-center gap-2" title={summary.current_step_title ?? "plan in progress"}>
      <div
        role="progressbar"
        aria-valuenow={summary.completed}
        aria-valuemin={0}
        aria-valuemax={summary.total}
        aria-label={summary.current_step_title ? `${steps}; current step ${summary.current_step_title}` : steps}
        className="h-1 flex-1 rounded-full bg-surface-800 overflow-hidden"
      >
        <div className="h-full bg-brand-400 transition-all" style={{ width: `${pct}%` }} />
      </div>
      <span className="text-[10px] md:text-meta font-mono tabular-nums text-text-dim shrink-0">
        {summary.completed}/{summary.total}
      </span>
    </div>
  );
}

/** The newest working subagents as display-only rows; the Session row stays the only control.
 *  The rows are hidden from the accessibility tree so they stay out of the link's name; a hidden
 *  summary describes the link instead. */
function SubagentRows({ summaryId, groups }: { summaryId: string; groups: SubagentGroup[] }) {
  const hidden = groups.reduce((sum, g) => sum + g.hidden, 0);
  const state = (c: SubagentSummary) => `${c.title}, ${c.state === "requires_action" ? "needs input" : "working"}`;
  const summary = [
    ...groups.flatMap((g) => g.shown.map((c) => (g.label ? `${g.label}: ${state(c)}` : state(c)))),
    ...(hidden > 0 ? [`${hidden} more`] : []),
  ].join("; ");
  return (
    <div
      aria-hidden="true"
      className="mt-0.5 ml-3 border-l border-surface-700/50 pl-2 text-meta text-text-secondary"
      data-testid="sidebar-subagent-rows"
    >
      <span id={summaryId} hidden>
        {summary}
      </span>
      {groups.map((g) => (
        <Fragment key={g.sessionId}>
          {g.label && g.shown.length > 0 && (
            <span data-testid="sidebar-subagent-group" className="block truncate text-text-muted" title={g.label}>
              {g.label}
            </span>
          )}
          {g.shown.map((child) => (
            <span
              key={`${g.sessionId}:${child.id}`}
              data-testid="sidebar-subagent-row"
              className="flex items-center gap-1.5"
            >
              <span className="shrink-0 font-mono">{child.state === "requires_action" ? "!" : "●"}</span>
              <span className="truncate" title={child.title}>
                {child.title}
              </span>
            </span>
          ))}
        </Fragment>
      ))}
      {hidden > 0 && <span className="block">+{hidden} more</span>}
    </div>
  );
}

/** Plugin line, plan progress, subagents, and multi-repo chips below the label; hidden in the compact rail. */
export function RowSubRows({
  first,
  subagentGroups,
}: {
  first: SessionResponse | undefined;
  subagentGroups: SubagentGroup[];
}) {
  if (!first) return null;
  const plan = first.plan_summary;
  // A finished plan on an idle session is static clutter; it returns with the next prompt.
  const showPlan = plan && plan.total > 0 && !(plan.completed >= plan.total && first.status === "Idle");
  return (
    <>
      <PluginRowLine sessionId={first.id} />
      {showPlan && <PlanProgressMini summary={plan} />}
      {subagentGroups.length > 0 && <SubagentRows summaryId={subagentSummaryId(first.id)} groups={subagentGroups} />}
      {(first.workspace_repos?.length ?? 0) > 1 && (
        <span
          className="mt-0.5 flex flex-wrap gap-1 text-[10px] md:text-meta font-mono text-text-secondary"
          title={first.workspace_repos.map((r) => r.source_path).join("\n")}
        >
          {first.workspace_repos.map((r) => (
            <span
              key={r.source_path}
              className="px-1 py-px bg-surface-800/50 border border-surface-700/40 rounded text-text-secondary"
            >
              {r.name}
            </span>
          ))}
        </span>
      )}
    </>
  );
}
