// The session's background work, shells and sub-agents, from the store fed by
// StructuredView's existing WebSocket, so this pane opens no connection of its own.

import { useCallback, useEffect, useMemo, useState } from "react";
import { Bot, ChevronDown, ChevronLeft, ChevronRight, Workflow } from "lucide-react";

import {
  useActivity,
  useBackgroundAgents,
  useBackgroundTasks,
  useLifecycleRuns,
  useSubagents,
  useWorkflowRuns,
} from "../../hooks/useAcpSession";
import {
  MAX_FINISHED_BACKGROUND_TASKS,
  shellTasks,
  type BackgroundAgent,
  type BackgroundAgentStatus,
  type BackgroundTaskStatus,
  type LifecycleRun,
  type SubagentRecord,
} from "../../lib/acpTypes";
import type { AgentProfile } from "../../lib/agentProfile";
import { AgentProfileProvider, useAgentProfile } from "../../lib/agentProfileContext";
import { cancelSubagent } from "../../lib/api";
import { reportError } from "../../lib/toastBus";
import {
  BackgroundAgentsContext,
  findSubagent,
  isActiveAgent,
  isStoppable,
  paneAgents,
  type PaneAgent,
  workflowPhases,
  workflowRunning,
} from "./backgroundAgentsContext";
import { ShellDetailModal, ShellRow } from "./BackgroundShells";
import { fromBackground } from "./subagents/model";
import { StopSession, StopSubagent } from "./subagents/StopSession";
import { SubagentDetail } from "./subagents/SubagentDetail";
import { BUTTON_GHOST_SM, CAPTION_INLINE, ROW_CAPTION } from "../../lib/surfaces";

type Entry =
  | { kind: "agent"; agent: BackgroundAgent }
  | { kind: "workflow"; runId: string; name: string; agents: BackgroundAgent[] };

/** Plain agents as they sort; a workflow's agents together, where its first one sorts. */
function entries(sorted: BackgroundAgent[], all: BackgroundAgent[]): Entry[] {
  const seen = new Set<string>();
  const out: Entry[] = [];
  for (const agent of sorted) {
    const workflow = agent.workflow;
    if (!workflow) {
      out.push({ kind: "agent", agent });
    } else if (!seen.has(workflow.run_id)) {
      seen.add(workflow.run_id);
      const agents = all.filter((a) => a.workflow?.run_id === workflow.run_id);
      out.push({ kind: "workflow", runId: workflow.run_id, name: workflow.name, agents });
    }
  }
  return out;
}

export interface AgentFocus {
  agentId: string;
  /** Distinguishes repeat requests for the same agent. */
  nonce: number;
}

interface PanelProps {
  sessionId: string | null;
  /** Cancel is unavailable on a read-only server. */
  readOnly?: boolean;
  /** An agent to open on; set when an inline card asks for its detail. */
  focus?: AgentFocus | null;
  /** Reveals the transcript where the pane covers it, as on mobile. */
  onShowThread?: () => void;
  /** The session's `agent_profile`; the pane sits outside the structured view's provider. */
  agentProfile?: AgentProfile;
}

type Kind = "all" | "shells" | "agents";

export function BackgroundAgentsPanel({ agentProfile, ...props }: PanelProps) {
  return (
    <AgentProfileProvider profile={agentProfile}>
      <PanelBody {...props} />
    </AgentProfileProvider>
  );
}

function PanelBody({ sessionId, readOnly, focus, onShowThread }: Omit<PanelProps, "agentProfile">) {
  const profile = useAgentProfile();
  const background = useBackgroundAgents(sessionId);
  const subagents = useSubagents(sessionId);
  const activity = useActivity(sessionId);
  const agents = useMemo(
    () => paneAgents(background, subagents, activity, profile),
    [background, subagents, activity, profile],
  );
  const stopSession = readOnly ? null : sessionId;
  const backgroundTasks = useBackgroundTasks(sessionId);
  const workflowRuns = useWorkflowRuns(sessionId);
  const shells = useMemo(() => shellTasks(backgroundTasks), [backgroundTasks]);
  const lifecycleRuns = useLifecycleRuns(sessionId);
  const [kind, setKind] = useState<Kind>("all");
  const [openShell, setOpenShell] = useState<string | null>(null);
  const closeShell = useCallback(() => setOpenShell(null), []);
  const [selected, setSelected] = useState<string | null>(focus?.agentId ?? null);
  const [seenFocus, setSeenFocus] = useState(focus);
  if (focus !== seenFocus) {
    setSeenFocus(focus);
    if (focus) setSelected(focus.agentId);
  }

  // Running first, then most-recently-started within each group.
  const sorted = useMemo(
    () =>
      [...agents].sort((a, b) => {
        const ra = isActiveAgent(a) ? 0 : 1;
        const rb = isActiveAgent(b) ? 0 : 1;
        if (ra !== rb) return ra - rb;
        return b.startedAt.localeCompare(a.startedAt);
      }),
    [agents],
  );
  const context = useMemo(
    () => ({
      sessionId: sessionId ?? undefined,
      agents,
      subagents,
      readOnly,
      cancelSubagent: async (childId: string) => {
        const error = sessionId ? await cancelSubagent(sessionId, childId) : null;
        if (error) reportError(error);
      },
    }),
    [sessionId, agents, subagents, readOnly],
  );

  // A run with agents lists as their group instead of a row of its own.
  const grouped = new Set(agents.map((a) => a.workflow?.run_id));
  const openRuns = lifecycleRuns.filter((r) => !grouped.has(r.runId)).map((run) => ({ key: run.runId, run }));
  const endedRuns = Object.entries(workflowRuns)
    .filter(([, r]) => r.claimed && r.finished && !grouped.has(r.taskId))
    .sort(([, a], [, b]) => (b.endedAt ?? "").localeCompare(a.endedAt ?? ""))
    .slice(0, MAX_FINISHED_BACKGROUND_TASKS)
    .map(([key, r]) => ({
      key,
      run: { runId: r.taskId, progress: { label: r.name } },
      status: r.status ?? "completed",
    }));
  const runCount = openRuns.length + endedRuns.length;

  if (agents.length === 0 && shells.length === 0 && runCount === 0) {
    return (
      <div className="flex h-full items-center justify-center px-4 text-center text-[13px] md:text-body leading-normal text-text-secondary">
        No background work yet. Async <span className="font-mono">Task</span> sub-agents,{" "}
        <span className="font-mono">Workflow</span> runs and background shell commands show up here.
      </div>
    );
  }

  const index = sorted.findIndex((a) => a.agentId === selected);
  if (index >= 0) {
    return (
      <BackgroundAgentsContext.Provider value={context}>
        <AgentDetailView
          agents={sorted}
          subagents={readOnly ? [] : subagents}
          index={index}
          onSelect={setSelected}
          onBack={() => setSelected(null)}
          onShowThread={onShowThread}
        />
      </BackgroundAgentsContext.Provider>
    );
  }

  // A stalled agent is no longer writing, so cancel would be a no-op.
  const running = agents.filter((a) => a.status === "running").length;
  // The chips show only while both kinds exist; without them every kind shows.
  const filter = agents.length > 0 && shells.length > 0 ? kind : "all";
  const showShells = filter !== "agents";
  const showAgents = filter !== "shells";
  const live = (entry: Entry) =>
    entry.kind === "agent"
      ? isActiveAgent(entry.agent)
      : workflowRunning(workflowRuns[entry.agents[0]!.toolCallId], entry.agents) ||
        lifecycleRuns.some((r) => r.runId === entry.agents[0]!.workflow?.run_id);
  const all = showAgents ? entries(sorted, agents) : [];
  const shellsBy = (finished: boolean) =>
    showShells ? shells.filter((s) => (s.status !== "running") === finished).reverse() : [];
  const groups: {
    label: string;
    runs: { key: string; run: LifecycleRun; status?: BackgroundTaskStatus }[];
    shells: typeof shells;
    entries: Entry[];
  }[] = [
    { label: "Running", runs: showAgents ? openRuns : [], shells: shellsBy(false), entries: all.filter(live) },
    {
      label: "Recent",
      runs: showAgents ? endedRuns : [],
      shells: shellsBy(true),
      entries: all.filter((e) => !live(e)),
    },
  ];
  const opened = shells.find((s) => s.taskId === openShell);
  const chip = (value: Kind, label: string) => (
    <button
      key={value}
      type="button"
      aria-pressed={kind === value}
      onClick={() => setKind(value)}
      className={`h-6 max-md:h-9 cursor-pointer rounded-md px-2 text-[12px] md:text-meta transition-colors ${kind === value ? "bg-surface-700/70 text-text-primary" : "text-text-dim hover:text-text-secondary"}`}
    >
      {label}
    </button>
  );

  return (
    <div className="flex h-full flex-col overflow-y-auto">
      <div className="flex flex-wrap items-center gap-2 border-b border-surface-700/50 px-3 py-1.5">
        <span className={CAPTION_INLINE}>Background · {agents.length + shells.length + runCount}</span>
        <span className="flex flex-1 items-center gap-0.5" role="group" aria-label="Filter background work">
          {agents.length > 0 &&
            shells.length > 0 && [
              chip("all", "All"),
              chip("shells", `Shells ${shells.length}`),
              chip("agents", `Agents ${agents.length}`),
            ]}
        </span>
        {running > 0 && sessionId && !readOnly && <StopSession sessionId={sessionId} running={running} />}
      </div>
      {groups.map(
        (group) =>
          group.runs.length + group.shells.length + group.entries.length > 0 && (
            <div key={group.label} className="border-b border-surface-700/50">
              <div className={ROW_CAPTION}>
                {group.label} · {group.runs.length + group.shells.length + group.entries.length}
              </div>
              {group.runs.map((r) => (
                <LifecycleRunRow key={r.key} run={r.run} status={r.status} />
              ))}
              {group.shells.map((s) => (
                <ShellRow key={s.taskId} shell={s} onOpen={setOpenShell} />
              ))}
              {group.entries.map((entry) =>
                entry.kind === "agent" ? (
                  <AgentRow
                    key={entry.agent.agentId}
                    agent={entry.agent}
                    onSelect={setSelected}
                    sessionId={stopSession}
                    subagents={subagents}
                  />
                ) : (
                  <WorkflowGroup
                    key={entry.runId}
                    name={entry.name}
                    agents={entry.agents}
                    onSelect={setSelected}
                    sessionId={stopSession}
                    subagents={subagents}
                    live={live(entry)}
                    status={workflowRuns[entry.agents[0]!.toolCallId]?.status}
                  />
                ),
              )}
            </div>
          ),
      )}
      {opened && sessionId && (
        <ShellDetailModal
          key={`${sessionId}:${opened.taskId}`}
          sessionId={sessionId}
          shell={opened}
          onClose={closeShell}
        />
      )}
    </div>
  );
}

/** The shared detail view for one agent, stepping through the list in its order. */
function AgentDetailView({
  agents,
  subagents,
  index,
  onSelect,
  onBack,
  onShowThread,
}: {
  agents: PaneAgent[];
  subagents: SubagentRecord[];
  index: number;
  onSelect: (id: string) => void;
  onBack: () => void;
  onShowThread?: () => void;
}) {
  const agent = agents[index]!;
  const record = useMemo(() => agent.record ?? fromBackground(agent), [agent]);
  const roster = findSubagent(subagents, agent.toolCallId);
  const inThread = useMemo(
    () => document.querySelector(`[data-tool-id="${CSS.escape(agent.toolCallId)}"]`) !== null,
    [agent.toolCallId],
  );
  const step = (by: number) => onSelect(agents[index + by]!.agentId);
  const NAV = "rounded p-1 text-text-dim hover:text-text-secondary disabled:opacity-30";
  return (
    <div className="flex h-full flex-col overflow-y-auto">
      <div className="flex items-center gap-2 border-b border-surface-700/50 px-2 py-1.5 text-[12px] md:text-meta text-text-dim">
        <button type="button" onClick={onBack} className="inline-flex items-center gap-0.5 hover:text-text-secondary">
          <ChevronLeft className="h-3.5 w-3.5" />
          All background work
        </button>
        <span className="flex-1 text-center">
          Subagent {index + 1} of {agents.length}
        </span>
        <button
          type="button"
          aria-label="Previous subagent"
          disabled={index === 0}
          onClick={() => step(-1)}
          className={NAV}
        >
          <ChevronLeft className="h-4 w-4" />
        </button>
        <button
          type="button"
          aria-label="Next subagent"
          disabled={index === agents.length - 1}
          onClick={() => step(1)}
          className={NAV}
        >
          <ChevronRight className="h-4 w-4" />
        </button>
      </div>
      <div className="px-2">
        <SubagentDetail
          key={agent.agentId}
          record={record}
          alwaysOpen
          stopChildId={isStoppable(roster) && isActiveAgent(agent) ? roster.session_id : undefined}
          actions={
            inThread && (
              <button
                type="button"
                onClick={() => {
                  onShowThread?.();
                  requestAnimationFrame(() =>
                    document
                      .querySelector(`[data-tool-id="${CSS.escape(agent.toolCallId)}"]`)
                      ?.scrollIntoView({ block: "center" }),
                  );
                }}
                className={BUTTON_GHOST_SM}
              >
                Show in thread
              </button>
            )
          }
        />
      </div>
    </div>
  );
}

/** A `_meta.aoe` workflow run: its label (else run id) and progress when the agent reports it. */
function LifecycleRunRow({ run, status }: { run: LifecycleRun; status?: BackgroundTaskStatus }) {
  const { label, completed, total } = run.progress ?? {};
  const count = completed == null ? null : total == null ? `${completed}` : `${completed}/${total}`;
  const percent = completed != null && total ? Math.min(100, Math.round((completed / total) * 100)) : null;
  return (
    <div className="border-b border-surface-800 px-3 py-2">
      <div className="flex items-center gap-2">
        <StatusDot status={RUN_DOT[status ?? "running"]} />
        <Workflow className="h-3.5 w-3.5 shrink-0 text-text-dim" />
        <span className="min-w-0 flex-1 truncate text-xs md:text-meta text-text-secondary" title={label || run.runId}>
          {label || run.runId}
        </span>
        {count && <span className="shrink-0 text-[11px] md:text-meta tabular-nums text-text-dim">{count}</span>}
        {status && <RunOutcome status={status} />}
      </div>
      {!status && (
        <span className="sr-only" role="status" aria-live="polite">
          {label || run.runId}
          {count ? ` ${count}` : ""}
        </span>
      )}
      {percent != null && (
        <div
          role="progressbar"
          aria-label={label || run.runId}
          aria-valuemin={0}
          aria-valuemax={100}
          aria-valuenow={percent}
          className="ml-9 mt-1.5 h-1 rounded bg-surface-700"
        >
          <div className="h-full rounded bg-status-running" style={{ width: `${percent}%` }} />
        </div>
      )}
    </div>
  );
}

function WorkflowGroup({
  name,
  agents,
  live,
  status,
  onSelect,
  sessionId,
  subagents,
}: {
  name: string;
  agents: BackgroundAgent[];
  live: boolean;
  status?: BackgroundTaskStatus;
  onSelect: (id: string) => void;
  sessionId: string | null;
  subagents: SubagentRecord[];
}) {
  const [open, setOpen] = useState(true);
  const done = agents.filter((a) => !isActiveAgent(a)).length;
  return (
    <div className="border-b border-surface-700/50">
      <button
        type="button"
        onClick={() => setOpen((v) => !v)}
        className="flex w-full items-center gap-2 px-3 py-2 text-left hover:bg-surface-800"
      >
        <StatusDot status={status ? RUN_DOT[status] : live ? "running" : "completed"} />
        <Workflow className="h-3.5 w-3.5 shrink-0 text-text-dim" />
        <span className="min-w-0 flex-1 truncate text-xs md:text-meta text-text-secondary">{name}</span>
        <span className="shrink-0 text-[11px] md:text-meta tabular-nums text-text-dim">
          {done} of {agents.length} done
        </span>
        {status && status !== "completed" && <RunOutcome status={status} />}
        <ChevronDown
          className={`h-3.5 w-3.5 shrink-0 text-text-dim transition-transform ${open ? "rotate-180" : ""}`}
        />
      </button>
      {open &&
        workflowPhases(agents).map(({ phase, agents: phaseAgents }) => (
          <div key={phase} className="pl-3">
            {phase && (
              <div className={ROW_CAPTION}>
                {phase} · {phaseAgents.filter((a) => !isActiveAgent(a)).length}/{phaseAgents.length}
              </div>
            )}
            {phaseAgents.map((a) => (
              <AgentRow key={a.agentId} agent={a} onSelect={onSelect} sessionId={sessionId} subagents={subagents} />
            ))}
          </div>
        ))}
    </div>
  );
}

function AgentRow({
  agent,
  onSelect,
  sessionId,
  subagents,
}: {
  agent: BackgroundAgent;
  onSelect: (id: string) => void;
  sessionId: string | null;
  subagents: SubagentRecord[];
}) {
  const [stopError, setStopError] = useState<string | null>(null);
  const roster = findSubagent(subagents, agent.toolCallId);
  const stoppable = !!roster?.cancel_capable && !!sessionId && isActiveAgent(agent);
  return (
    <div className="border-b border-surface-700/30">
      <div className="flex flex-wrap items-center pr-2 hover:bg-surface-800">
        <button
          type="button"
          onClick={() => onSelect(agent.agentId)}
          className="flex min-w-0 flex-1 items-center gap-2 px-3 py-2 text-left"
        >
          <StatusDot status={agent.status} />
          <Bot className="h-3.5 w-3.5 shrink-0 text-text-dim" />
          <span className="min-w-0 flex-1 truncate text-xs md:text-meta text-text-secondary">
            {agent.description || "Sub-agent"}
          </span>
          <Elapsed startedAt={agent.startedAt} endedAt={agent.endedAt} active={isActiveAgent(agent)} />
          <StatusLabel status={agent.status} toolCount={agent.toolCount} />
          <ChevronRight className="h-3.5 w-3.5 shrink-0 text-text-dim" />
        </button>
        {stoppable && (
          <StopSubagent
            childId={roster.session_id}
            cancel={async (id) => setStopError(await cancelSubagent(sessionId, id))}
          />
        )}
      </div>
      {stopError && <div className="px-3 pb-1.5 pl-9 text-[11px] md:text-meta text-status-error">{stopError}</div>}
      {agent.lastText && (
        <div className="truncate px-3 pb-1.5 pl-9 text-meta text-text-secondary">{agent.lastText}</div>
      )}
    </div>
  );
}

const RUN_DOT: Record<BackgroundTaskStatus, BackgroundAgentStatus> = {
  running: "running",
  completed: "completed",
  failed: "error",
  stopped: "stopped",
  killed: "stopped",
};

function RunOutcome({ status }: { status: BackgroundTaskStatus }) {
  const tone = status === "failed" ? "text-status-error" : "text-text-dim";
  return (
    <span className={`shrink-0 text-[11px] md:text-meta ${tone}`}>{status === "completed" ? "done" : status}</span>
  );
}

function StatusDot({ status }: { status: BackgroundAgentStatus }) {
  const cls =
    status === "running"
      ? "bg-status-running animate-pulse"
      : status === "requires_action"
        ? "bg-status-waiting"
        : status === "completed"
          ? "bg-status-running"
          : status === "error"
            ? "bg-status-error"
            : "bg-text-dim/60"; // stalled / detached / unknown
  return <span className={`h-2 w-2 shrink-0 rounded-full ${cls}`} />;
}

const STATUS_LABELS: Record<Exclude<BackgroundAgentStatus, "running">, string> = {
  completed: "done",
  stopped: "stopped",
  stalled: "stalled",
  detached: "detached",
  error: "error",
  requires_action: "Waiting on you",
  unknown: "Unknown",
};

function StatusLabel({ status, toolCount }: { status: BackgroundAgentStatus; toolCount: number }) {
  if (status === "running") {
    return (
      <span className="shrink-0 text-[11px] md:text-meta text-text-dim">
        running{toolCount > 0 ? ` · ${toolCount} ${toolCount === 1 ? "tool" : "tools"}` : ""}
      </span>
    );
  }
  const label = STATUS_LABELS[status];
  const tone = status === "error" ? "text-status-error" : "text-text-dim";
  return <span className={`shrink-0 text-[11px] md:text-meta ${tone}`}>{label}</span>;
}

/** Live-ticking while active, fixed once ended; absent for a terminal agent with no end time. */
function Elapsed({ startedAt, endedAt, active }: { startedAt: string; endedAt: string | null; active: boolean }) {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (!active || endedAt) return;
    const id = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(id);
  }, [active, endedAt]);
  if (!active && !endedAt) return null;
  const start = Date.parse(startedAt);
  if (!Number.isFinite(start)) return null;
  const end = endedAt ? Date.parse(endedAt) : now;
  if (!Number.isFinite(end)) return null;
  return (
    <span className="shrink-0 text-[11px] md:text-meta tabular-nums text-text-dim">
      {formatElapsed(Math.max(0, end - start))}
    </span>
  );
}

function formatElapsed(ms: number): string {
  const s = Math.floor(ms / 1000);
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}m ${s % 60}s`;
  const h = Math.floor(m / 60);
  return `${h}h ${m % 60}m`;
}
