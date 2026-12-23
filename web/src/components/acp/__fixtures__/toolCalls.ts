// Reusable ToolCall / ActivityRow fixtures for structured view per-kind
// render tests. Shapes mirror the wire types emitted by
// `src/acp/state.rs` and consumed by `ToolCards.tsx`.

import type { ActivityRow, ToolCall } from "../../../lib/acpTypes";

export function makeToolCall(over: Partial<ToolCall> = {}): ToolCall {
  return {
    id: "tc-1",
    name: "Tool",
    kind: "other",
    args_preview: "{}",
    started_at: "2026-05-21T00:00:00Z",
    ...over,
  };
}

export function makeCompletion(over: Partial<ActivityRow> = {}): ActivityRow {
  return {
    id: "row-1",
    kind: "tool_complete",
    text: "",
    toolCallId: "tc-1",
    at: "2026-05-21T00:00:01Z",
    ...over,
  };
}

export function makeError(over: Partial<ActivityRow> = {}): ActivityRow {
  return makeCompletion({ kind: "tool_error", text: "failed", ...over });
}

export function makeStopped(over: Partial<ActivityRow> = {}): ActivityRow {
  return makeCompletion({ kind: "tool_stopped", text: "", ...over });
}

export const fixtures = {
  bash: makeToolCall({
    id: "bash-1",
    name: "Bash",
    kind: "execute",
    args_preview: JSON.stringify({ command: "ls -la", description: "list" }),
  }),
  read: makeToolCall({
    id: "read-1",
    name: "Read",
    kind: "read",
    args_preview: JSON.stringify({ file_path: "/tmp/main.rs" }),
  }),
  edit: makeToolCall({
    id: "edit-1",
    name: "Edit",
    kind: "edit",
    args_preview: JSON.stringify({
      file_path: "/tmp/main.rs",
      old_string: "fn foo() {}",
      new_string: "fn foo() { bar(); }",
    }),
  }),
  write: makeToolCall({
    id: "write-1",
    name: "Write",
    kind: "edit",
    args_preview: JSON.stringify({
      file_path: "/tmp/new.rs",
      content: "fn main() {}",
    }),
  }),
  // Codex apply_patch: structured diff content, no legacy old_string/
  // new_string args. The card must read path + diff from tool.diffs and
  // never fall back to "(unknown file)". See #1721.
  codexEdit: makeToolCall({
    id: "codex-edit-1",
    name: "Edit src/codex.rs",
    kind: "edit",
    args_preview: "{}",
    diffs: [
      {
        path: "src/codex.rs",
        old_text: "let x = 1;",
        new_text: "let x = 2;",
        created_at: "2026-05-21T00:00:00Z",
      },
    ],
  }),
  // One patch touching multiple files: each path must render.
  codexEditMultiFile: makeToolCall({
    id: "codex-edit-multi-1",
    name: "apply_patch",
    kind: "edit",
    args_preview: "{}",
    diffs: [
      {
        path: "src/alpha.rs",
        old_text: "alpha old",
        new_text: "alpha new",
        created_at: "2026-05-21T00:00:00Z",
      },
      {
        path: "src/beta.rs",
        old_text: null,
        new_text: "beta created",
        created_at: "2026-05-21T00:00:00Z",
      },
    ],
  }),
  del: makeToolCall({
    id: "del-1",
    name: "Delete",
    kind: "delete",
    args_preview: JSON.stringify({ file_path: "/tmp/gone.rs" }),
  }),
  search: makeToolCall({
    id: "search-1",
    name: "Grep",
    kind: "search",
    args_preview: JSON.stringify({ pattern: "TODO", path: "/tmp" }),
  }),
  fetch: makeToolCall({
    id: "fetch-1",
    name: "WebFetch",
    kind: "fetch",
    args_preview: JSON.stringify({ url: "https://example.com" }),
  }),
  think: makeToolCall({
    id: "think-1",
    name: "Think",
    kind: "think",
    args_preview: JSON.stringify({ thought: "consider the problem" }),
  }),
  todoWrite: makeToolCall({
    id: "todo-1",
    name: "TodoWrite",
    kind: "other",
    args_preview: JSON.stringify({
      todos: [
        { content: "Step one", status: "completed", activeForm: "doing one" },
        { content: "Step two", status: "in_progress", activeForm: "doing two" },
        { content: "Step three", status: "pending", activeForm: "doing three" },
      ],
    }),
  }),
  skill: makeToolCall({
    id: "skill-1",
    name: "Skill",
    kind: "other",
    args_preview: JSON.stringify({ skill: "investigate" }),
  }),
  scheduleWakeup: makeToolCall({
    id: "sched-1",
    name: "ScheduleWakeup",
    kind: "other",
    args_preview: JSON.stringify({
      delaySeconds: 300,
      reason: "checking deploy",
      prompt: "<<autonomous-loop>>",
    }),
    // As the daemon synthesizes it from Claude's built-in table.
    tool_presentation: {
      icon: "clock",
      label: "scheduled wakeup",
      primary: "in 5m: checking deploy",
      omit_args: ["prompt"],
      synthesized: true,
    },
  }),
  toolSearch: makeToolCall({
    id: "toolsearch-1",
    name: "ToolSearch",
    kind: "other",
    args_preview: JSON.stringify({ query: "select:Read,Edit", max_results: 5 }),
    tool_presentation: { icon: "search", label: "tool search", primary: "select:Read,Edit", synthesized: true },
  }),
  monitor: makeToolCall({
    id: "monitor-1",
    name: "Monitor",
    kind: "other",
    args_preview: JSON.stringify({
      description: "errors in deploy.log",
      command: "tail -f deploy.log",
      persistent: true,
    }),
    tool_presentation: {
      icon: "activity",
      label: "monitor",
      primary: "errors in deploy.log",
      chips: ["persistent"],
      synthesized: true,
    },
  }),
  taskStop: makeToolCall({
    id: "taskstop-1",
    name: "TaskStop",
    kind: "other",
    args_preview: JSON.stringify({ task_id: "task-abc123" }),
    tool_presentation: { icon: "square", label: "task stop", primary: "task-abc123", synthesized: true },
  }),
  sendMessage: makeToolCall({
    id: "sendmessage-1",
    name: "SendMessage",
    kind: "other",
    args_preview: JSON.stringify({
      to: "ace246fde7e3ac073",
      summary: "Fix graph diff bug",
      message: "Follow-up fix details",
    }),
    tool_presentation: {
      icon: "send",
      label: "send message",
      primary: "ace246fde7e3ac073: Fix graph diff bug",
      synthesized: true,
    },
  }),
  mcp: makeToolCall({
    id: "mcp-1",
    name: "mcp__slack__send_message",
    kind: "other",
    args_preview: JSON.stringify({ channel: "#general", text: "hi" }),
  }),
  generic: makeToolCall({
    id: "gen-1",
    name: "WeirdTool",
    kind: "other",
    args_preview: JSON.stringify({ x: 1 }),
  }),
  // claude-agent-acp v0.37.0+ session-start memory recall (recall mode).
  // Adapter sends kind=read with structured _meta.claudeCode payload;
  // the structured view serializer surfaces the structured data on
  // tool.memory_recall so renderToolCard dispatches to MemoryRecallCard.
  memoryRecallList: makeToolCall({
    id: "mem-1",
    name: "Recalled 2 memories",
    kind: "read",
    args_preview: "{}",
    memory_recall: {
      mode: "recall",
      paths: [
        "/Users/test/.claude/projects/foo/memory/user_role.md",
        "/Users/test/.claude/projects/foo/memory/feedback_no_em_dashes.md",
      ],
    },
  }),
  // Synthesize mode: adapter packed the recalled file content into
  // ToolCall.content. The SDK wraps it in a <system-reminder> envelope
  // and prefixes each line with a cat -n line number; the card strips
  // both and renders the markdown body. See #2142.
  memoryRecallSynthesize: makeToolCall({
    id: "mem-2",
    name: "Recalled synthesized memory",
    kind: "read",
    args_preview: "{}",
    memory_recall: {
      mode: "synthesize",
      synthesized_text:
        "<system-reminder>\n     1\t# User profile\n     2\t\n     3\tUser is a senior engineer working on agent-of-empires.\n     4\t\n     5\t- prefers terse output\n     6\t- no em dashes\n</system-reminder>",
    },
  }),
};
