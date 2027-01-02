/* eslint-disable react-refresh/only-export-components */
import { useMemo, useState } from "react";
import { ListChecks } from "lucide-react";

import { parseJsonObject, todoItemsFromArgs } from "../../lib/acpArgs";
import type { ActivityRow, ToolCall } from "../../lib/acpTypes";
import { classifyMcp } from "../../lib/mcpClassify";
import { useAgentProfile } from "../../lib/agentProfileContext";
import type { AgentProfile } from "../../lib/agentProfile";
import { checklistMarkdown, type ChecklistStatus } from "../../lib/checklistMarkdown";
import { CopyMarkdownButton } from "./CopyMarkdownButton";
import {
  CardChrome,
  spanTimes,
  statusFor,
  useToolCardExpansion,
  WithheldReply,
  type Status,
  type ToolCardProps,
} from "./ToolCardChrome";
import { useToolDisplayMode } from "./ToolDisplayMode";
import { ToolErrorBody } from "./ToolErrorBody";
import { ToolIdProvider, useToolExpansionStore } from "./ToolExpansion";

type TodoStatus = "pending" | "in_progress" | "completed" | "cancelled";

interface TodoItem {
  content: string;
  status: TodoStatus;
}

/** A `todo_list` presentation role or the profile's opt-in marks a todo tool
 *  (opencode sends no role). `args.todos` must carry the full list: a start
 *  frame without it yet is not a clear, while `todos: []` is a real one. */
export function classifyTodoWrite(
  tool: ToolCall,
  profile: AgentProfile,
): { isTodoWrite: true; todos: TodoItem[] } | { isTodoWrite: false } {
  if (classifyMcp(tool, profile).isMcp) return { isTodoWrite: false };
  const role = tool.tool_presentation?.role;
  // Any other explicit role outranks the profile's opt-in, as does a todo_list role on a kind
  // that is neither "other" nor "think", the kind Claude gives its todo call.
  const isTodoRole = role === "todo_list" && tool.kind === "other";
  const outranked = role && (role !== "todo_list" || tool.kind !== "think");
  if (!isTodoRole && (outranked || !profile.todos)) return { isTodoWrite: false };
  const args = parseJsonObject(tool.args_preview);
  if (!Array.isArray(args?.todos)) return { isTodoWrite: false };
  const todos = todoItemsFromArgs(args).map((entry) => ({
    content: entry.content,
    status: normaliseTodoStatus(entry.status),
  }));
  return { isTodoWrite: true, todos };
}

const STATUS_ALIASES: Record<string, TodoStatus> = {
  in_progress: "in_progress",
  "in-progress": "in_progress",
  active: "in_progress",
  completed: "completed",
  complete: "completed",
  done: "completed",
  cancelled: "cancelled",
  canceled: "cancelled",
  abandoned: "cancelled",
};

function normaliseTodoStatus(raw: unknown): TodoStatus {
  const s = typeof raw === "string" ? raw.toLowerCase() : "";
  return Object.hasOwn(STATUS_ALIASES, s) ? STATUS_ALIASES[s]! : "pending";
}

const TODO_STYLE: Record<TodoStatus, [glyph: string, className: string]> = {
  pending: ["☐", "text-text-secondary"],
  in_progress: ["▶", "text-brand-400"],
  completed: ["✓", "text-emerald-400 line-through opacity-70"],
  cancelled: ["⊘", "text-text-dim line-through"],
};

const BREAKDOWN_ORDER: [TodoStatus, string][] = [
  ["in_progress", "active"],
  ["pending", "pending"],
  ["completed", "done"],
  ["cancelled", "cancelled"],
];

function todoBreakdown(todos: TodoItem[]): string[] {
  return BREAKDOWN_ORDER.flatMap(([status, word]) => {
    const n = todos.filter((t) => t.status === status).length;
    return n > 0 ? [`${n} ${word}`] : [];
  });
}

function Breakdown({ todos }: { todos: TodoItem[] }) {
  const breakdown = todoBreakdown(todos);
  return breakdown.length > 0 && <span className="ml-2 text-text-dim">· {breakdown.join(" · ")}</span>;
}

const CHECKLIST_STATUS: Record<TodoStatus, ChecklistStatus> = {
  pending: "pending",
  in_progress: "in_progress",
  completed: "done",
  cancelled: "cancelled",
};

const todosMarkdown = (todos: TodoItem[]) =>
  checklistMarkdown(todos.map((t) => ({ text: t.content, status: CHECKLIST_STATUS[t.status] })));

function TodoList({ todos }: { todos: TodoItem[] }) {
  if (todos.length === 0) {
    return (
      <div className="border-t border-surface-800 bg-surface-950 px-3 py-2 text-meta text-text-secondary">
        todos cleared
      </div>
    );
  }
  return (
    <div className="border-t border-surface-800 bg-surface-950 px-3 py-2">
      <div className="-mt-1 mb-0.5 flex justify-end">
        <CopyMarkdownButton compact source={todosMarkdown(todos)} label="Copy todos" />
      </div>
      <ul className="flex flex-col gap-1 font-mono text-xs md:text-meta">
        {todos.map((t, i) => (
          <li key={`${i}-${t.content}`} className={`flex items-start gap-2 ${TODO_STYLE[t.status][1]}`}>
            <span className="select-none w-4 shrink-0 text-center">{TODO_STYLE[t.status][0]}</span>
            <span className="min-w-0 flex-1 whitespace-pre-wrap break-words">{t.content}</span>
          </li>
        ))}
      </ul>
    </div>
  );
}

export function TodoUpdateCard({ tool, result, todos }: ToolCardProps & { todos: TodoItem[] }) {
  const status = statusFor(result);
  const [open, setOpen] = useToolCardExpansion(status, todos.length <= 5);
  return (
    <CardChrome
      status={status}
      icon={<ListChecks className="h-3.5 w-3.5" />}
      label="todos"
      primary={
        <>
          <span>{todos.length === 0 ? "todos cleared" : `${todos.length} items`}</span>
          <Breakdown todos={todos} />
        </>
      }
      expanded={open}
      onToggle={() => setOpen((v) => !v)}
      startedAt={tool.started_at}
      endedAt={result?.at}
      body={
        <ToolErrorBody status={status} errorText={result?.text}>
          <TodoList todos={todos} />
        </ToolErrorBody>
      }
    />
  );
}

/** A run of todo snapshots folded into one card: the latest list stays visible,
 *  each update is behind the expand toggle. */
export function TodoGroupCard({ items }: { items: ToolCardProps[] }) {
  const profile = useAgentProfile();
  // Updates open by default (small lists) are not the reader's choice, and the
  // latest list shows in the preview anyway, so only an explicit toggle seeds the group open.
  const store = useToolExpansionStore();
  const density = useToolDisplayMode();
  const [open, setOpen] = useState(() => items.some((i) => store?.isOpen(i.tool.id, density, false)));
  const snapshots = useMemo(
    () =>
      items.flatMap((it) => {
        const c = classifyTodoWrite(it.tool, profile);
        return c.isTodoWrite ? [{ tool: it.tool, result: it.result, todos: c.todos }] : [];
      }),
    [items, profile],
  );
  if (snapshots.length === 0) return null;

  // Preview the latest snapshot that became live state; the header reflects the latest attempt.
  const latestAttempt = snapshots[snapshots.length - 1]!;
  const failedOrStopped = (r?: ActivityRow) => r?.kind === "tool_error" || r?.kind === "tool_stopped";
  const preview = snapshots.findLast((s) => !failedOrStopped(s.result)) ?? latestAttempt;
  const latestFailed = latestAttempt.result?.kind === "tool_error";
  const latestStopped = latestAttempt.result?.kind === "tool_stopped";
  const running = snapshots.some((s) => !s.result);
  const withheld = snapshots.filter((s) => s.result?.outputRedacted).length;
  const status: Status = running ? "running" : latestFailed ? "err" : latestStopped ? "stopped" : "ok";

  return (
    <CardChrome
      status={status}
      neutralOnDone={!latestFailed && !latestStopped}
      icon={<ListChecks className="h-3.5 w-3.5" />}
      label="todos"
      primary={
        <>
          <span>updated {snapshots.length} times</span>
          <Breakdown todos={preview.todos} />
          {withheld > 0 && !open && (
            <span className="ml-2 text-text-dim">
              · {withheld} {withheld === 1 ? "reply" : "replies"} withheld
            </span>
          )}
        </>
      }
      expanded={open}
      onToggle={() => setOpen((v) => !v)}
      {...spanTimes(snapshots)}
      subBody={preview.result?.kind === "tool_error" ? undefined : <TodoList todos={preview.todos} />}
      body={
        <div className="border-t border-surface-800 bg-surface-900/30 px-2 py-1">
          {snapshots.map((s) => (
            <ToolIdProvider key={s.tool.id} id={s.tool.id}>
              <TodoUpdateCard tool={s.tool} result={s.result} todos={s.todos} />
              <WithheldReply result={s.result} />
            </ToolIdProvider>
          ))}
        </div>
      }
    />
  );
}
