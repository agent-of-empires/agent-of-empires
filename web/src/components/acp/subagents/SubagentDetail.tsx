// One sub-agent as Input, Activity and Output, the same in the thread, the pane and on mobile.

import { ChevronDown, Sparkles } from "lucide-react";
import { useEffect, useId, useRef, useState, type ReactNode } from "react";

import { CopyMarkdownButton } from "../CopyMarkdownButton";
import { BELOW_PROMPT_BAR } from "../PromptBar";
import { formatDurationSeconds, useToolCardExpansion, type Status } from "../ToolCardChrome";
import { useBackgroundAgentsContextValue } from "../backgroundAgentsContext";
import { ActivityFilters, ActivityRows } from "./ActivitySection";
import type { ActivityFilter } from "./activityFold";
import { PreviewMarkdown, SteppedMarkdown } from "./LongMarkdown";
import type { SubagentRecord, SubagentStatus } from "./model";
import { StopSession, StopSubagent } from "./StopSession";
import { BUTTON_INLINE } from "../../../lib/surfaces";

const STATUS: Record<SubagentStatus, { glyph: string; word: string; dot: string; tone: string }> = {
  running: { glyph: "●", word: "running", dot: "bg-status-running animate-pulse", tone: "text-text-dim" },
  waiting: { glyph: "●", word: "Waiting on you", dot: "bg-status-waiting animate-pulse", tone: "text-text-dim" },
  done: { glyph: "✓", word: "done", dot: "bg-status-running", tone: "text-text-dim" },
  stopped: { glyph: "■", word: "stopped", dot: "bg-text-dim/60", tone: "text-text-dim" },
  failed: { glyph: "✕", word: "failed", dot: "bg-status-error", tone: "text-status-error" },
  stalled: { glyph: "!", word: "stalled", dot: "bg-text-dim/60", tone: "text-text-dim" },
  detached: { glyph: "○", word: "detached", dot: "bg-text-dim/60", tone: "text-text-dim" },
  unknown: { glyph: "?", word: "Unknown", dot: "bg-text-dim/60", tone: "text-text-dim" },
};

const SECTION_HEAD = `sticky ${BELOW_PROMPT_BAR} z-10 flex items-center gap-2 px-3 py-1 text-[10px] md:text-meta uppercase tracking-wider`;

function toCardStatus(s: SubagentStatus): Status {
  return s === "running" || s === "waiting" ? "running" : s === "failed" ? "err" : s === "stopped" ? "stopped" : "ok";
}

function useElapsed(record: SubagentRecord): string | null {
  const live = (record.status === "running" || record.status === "waiting") && !record.endedAt;
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (!live) return;
    const id = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(id);
  }, [live]);
  if (!record.startedAt || (!live && !record.endedAt)) return null;
  const start = Date.parse(record.startedAt);
  const end = record.endedAt ? Date.parse(record.endedAt) : now;
  if (!Number.isFinite(start) || !Number.isFinite(end)) return null;
  return formatDurationSeconds((end - start) / 1000);
}

/** The one fact that changes with status, shown under the header. */
function summaryLine(r: SubagentRecord): string | null {
  const last = r.tools.length < r.toolCount ? undefined : r.tools.at(-1);
  const line = (t: string) => t.split("\n", 1)[0]!.trim();
  if (r.status === "running") {
    if (r.report) return line(r.report);
    if (last) return `${last.name}${last.target ? ` ${last.target}` : ""}`;
    if (r.lastTool) return r.lastTool;
    return r.latestNote ? line(r.latestNote) : null;
  }
  if (r.status === "failed") {
    const failing = r.tools.find((t) => t.status === "err");
    if (failing) return `${failing.name}${failing.target ? ` ${failing.target}` : ""} failed`;
    return r.error ? line(r.error) : null;
  }
  return r.report ? line(r.report) : null;
}

interface Props {
  record: SubagentRecord;
  /** Fixed open, as in the pane and the sheet; the thread card folds. */
  alwaysOpen?: boolean;
  /** Header actions beside the toggle, such as "Open in side pane". */
  actions?: ReactNode;
  /** The child session a Stop may cancel on its own. */
  stopChildId?: string;
}

export function SubagentDetail({ record, alwaysOpen = false, actions, stopChildId }: Props) {
  const [toggled, setOpen] = useToolCardExpansion(toCardStatus(record.status));
  const open = alwaysOpen || toggled;
  const uid = useId();
  const { sessionId, agents, readOnly, cancelSubagent } = useBackgroundAgentsContextValue();
  const elapsed = useElapsed(record);
  const st = STATUS[record.status];
  const errors = record.tools.filter((t) => t.status === "err").length;
  const summary = summaryLine(record);
  const running = agents.filter((a) => a.status === "running").length;
  const bodyRef = useRef<HTMLDivElement>(null);

  return (
    <section
      data-tool-id={record.id}
      data-testid="subagent-detail"
      className="@container isolate my-1 rounded-md border border-surface-700 bg-surface-800/50 text-sm"
    >
      {/* Actions wrap below the toggle when narrow; a Stop confirmation takes its own line. */}
      <div className="flex flex-wrap items-center justify-end gap-x-2 pr-2">
        <button
          type="button"
          aria-expanded={open}
          aria-controls={`${uid}-body`}
          disabled={alwaysOpen}
          onClick={() => setOpen((v) => !v)}
          className="flex min-w-0 flex-[1_1_18rem] items-center gap-2 px-3 py-1.5 text-left enabled:hover:bg-surface-800"
        >
          <span className={`h-2 w-2 shrink-0 rounded-full ${st.dot}`} />
          <Sparkles className="h-3.5 w-3.5 shrink-0 text-text-dim" />
          <span className="hidden text-[11px] md:text-meta uppercase tracking-wider text-text-dim @min-[480px]:inline">
            subagent
          </span>
          <span className="min-w-0 flex-1 truncate font-mono text-xs md:text-meta text-text-secondary">
            {record.description}
          </span>
          {record.background && (
            <span className="hidden rounded bg-surface-700 px-1.5 text-[10px] md:text-meta text-text-dim @min-[480px]:inline">
              background
            </span>
          )}
          {elapsed && <span className="shrink-0 text-[11px] md:text-meta tabular-nums text-text-dim">{elapsed}</span>}
          <span className={`shrink-0 text-[11px] md:text-meta ${st.tone}`}>
            <span aria-hidden>{st.glyph} </span>
            {st.word}
          </span>
          {!alwaysOpen && (
            <ChevronDown
              className={`h-3.5 w-3.5 shrink-0 text-text-dim transition-transform ${open ? "rotate-180" : ""}`}
            />
          )}
        </button>
        {actions}
        {stopChildId && cancelSubagent && !readOnly ? (
          <StopSubagent childId={stopChildId} cancel={cancelSubagent} />
        ) : (
          record.background &&
          record.status === "running" &&
          sessionId &&
          !readOnly && <StopSession sessionId={sessionId} running={running} />
        )}
      </div>
      <span className="sr-only" role="status" aria-live="polite">
        {record.description} {st.word}
      </span>
      {summary && (!open || alwaysOpen) && (
        <p className="truncate px-3 pb-1.5 pl-9 text-meta text-text-secondary">{summary}</p>
      )}
      {open && (
        <div id={`${uid}-body`} ref={bodyRef} className="border-t border-surface-800">
          {record.warning && <p className="px-3 py-1 text-[11px] md:text-meta text-status-error">{record.warning}</p>}
          <InputSection record={record} />
          {(record.toolCount > 0 || record.status === "running") && (
            <ActivitySection record={record} errors={errors} bodyRef={bodyRef} scrollToNewest={alwaysOpen} />
          )}
          <OutputSection record={record} />
        </div>
      )}
    </section>
  );
}

function InputSection({ record }: { record: SubagentRecord }) {
  const lines = record.status === "running" ? 1 : 4;
  return (
    <div className="bg-surface-900/50">
      <div className={`${SECTION_HEAD} bg-surface-900 text-text-dim`}>
        <span>Input</span>
        {record.model && <span className="font-mono normal-case">{record.model}</span>}
        {record.prompt && <CopyMarkdownButton compact source={record.prompt} label="Copy prompt" className="ml-auto" />}
      </div>
      <div className="px-3 pb-2 text-xs md:text-meta text-text-secondary">
        {record.prompt ? (
          <PreviewMarkdown text={record.prompt} lines={lines} noun="prompt" />
        ) : (
          <p className="text-meta text-text-secondary">(no prompt recorded)</p>
        )}
      </div>
    </div>
  );
}

function ActivitySection({
  record,
  errors,
  bodyRef,
  scrollToNewest,
}: {
  record: SubagentRecord;
  errors: number;
  bodyRef: React.RefObject<HTMLDivElement | null>;
  /** The pane and sheet scroll themselves; the thread follows its own transcript. */
  scrollToNewest: boolean;
}) {
  const running = record.status === "running";
  const [expanded, setExpanded] = useState<boolean | null>(null);
  const [following, setFollowing] = useState(true);
  const [filter, setFilter] = useState<ActivityFilter>("all");
  // Done agents keep Activity to its summary row; a running or failed one opens it.
  const open = expanded ?? (running || record.status === "failed");
  const { tools } = record;
  const { toolCount } = record;
  const summary = [
    `${toolCount} ${toolCount === 1 ? "call" : "calls"}`,
    tools.length < toolCount ? `first ${tools.length} shown` : null,
    errors ? `${errors} ${errors === 1 ? "error" : "errors"}` : null,
  ]
    .filter(Boolean)
    .join(" · ");
  const followed = open && running && following && filter === "all";
  const seenCount = useRef(tools.length);
  // Runs on commit, so only a new call scrolls, not the elapsed-time tick.
  const followNewest = (el: HTMLDivElement | null) => {
    if (!el || seenCount.current === tools.length) return;
    seenCount.current = tools.length;
    if (scrollToNewest && followed) el.lastElementChild?.scrollIntoView?.({ block: "nearest" });
  };
  const jump = () => {
    setExpanded(true);
    setFilter("all");
    setFollowing(false);
    requestAnimationFrame(() =>
      bodyRef.current?.querySelector('[data-activity-status="err"]')?.scrollIntoView({ block: "center" }),
    );
  };
  return (
    <div>
      <div className={`${SECTION_HEAD} bg-surface-800 text-text-dim`}>
        <button type="button" aria-expanded={open} onClick={() => setExpanded(!open)} className="uppercase">
          Activity
        </button>
        <span className="normal-case">{summary}</span>
        {open && running && (
          <button
            type="button"
            aria-pressed={following}
            onClick={() => setFollowing((v) => !v)}
            className={`${BUTTON_INLINE} normal-case tracking-normal`}
          >
            {following ? "Following" : "Follow"}
          </button>
        )}
        {record.status === "failed" && errors > 0 && (
          <button type="button" onClick={jump} className={`${BUTTON_INLINE} normal-case tracking-normal`}>
            Jump to failure
          </button>
        )}
        {open && tools.length > 8 && (
          <span className="ml-auto">
            <ActivityFilters tools={tools} filter={filter} onChange={setFilter} />
          </span>
        )}
      </div>
      {open && (
        <div ref={followNewest} className="overflow-hidden pb-1">
          <ActivityRows tools={tools} filter={filter} following={running && following} running={running} />
        </div>
      )}
    </div>
  );
}

function OutputSection({ record }: { record: SubagentRecord }) {
  const { status, report, latestNote, error } = record;
  let body: ReactNode;
  if (status === "failed") {
    body = (
      <>
        <pre className="whitespace-pre-wrap break-words font-mono text-[11px] md:text-meta text-status-error">
          {error}
        </pre>
        {!record.background && (
          <p className="mt-1 text-meta text-text-secondary">The main agent gets this error as the Task result.</p>
        )}
      </>
    );
  } else if (status === "stopped" && !report) {
    body = <p className="text-meta text-text-secondary">Stopped before it reported.</p>;
  } else if (status === "running" && !report) {
    body = latestNote ? (
      <>
        <p className="mb-1 text-meta text-text-secondary">Latest note, not the final report</p>
        <p className="whitespace-pre-wrap break-words">{latestNote}</p>
      </>
    ) : (
      <p className="text-meta text-text-secondary">Running…</p>
    );
  } else if (!report && (status === "stalled" || status === "detached")) {
    body = <p className="text-meta text-text-secondary">No activity; nothing to stop.</p>;
  } else if (!report && status === "done" && record.earlierReport !== undefined) {
    body = <p className="text-meta text-text-secondary">Final report not captured.</p>;
  } else if (!report) {
    body = (
      <p className="text-meta text-text-secondary">
        {record.tools.length > 0
          ? "Finished without writing a report; its tool results are in Activity."
          : "Finished without writing a report."}
      </p>
    );
  }
  return (
    <div className="bg-surface-800">
      <div className={`${SECTION_HEAD} bg-surface-800 text-text-bright`}>
        <span>Output</span>
        {report && <CopyMarkdownButton compact source={report} label="Copy report" className="ml-auto" />}
      </div>
      <div className="px-3 pb-2 text-xs md:text-meta text-text-primary">
        {body}
        {report && <SteppedMarkdown text={report} />}
        {record.earlierReport && (
          <div className="mt-2 text-text-secondary">
            <p className="mb-1 text-meta">Output from an earlier run</p>
            <SteppedMarkdown text={record.earlierReport} />
          </div>
        )}
      </div>
    </div>
  );
}
