// Converts the flat ActivityRow log into assistant-ui's message tree. Each user
// row opens a user message; agent rows collapse into one assistant message with
// tool calls folded into subagent and run groups.
// ThreadMessages.tsx rebuilds ToolCalls from the `_aoe_*` keys smuggled into argsText.

import type { ThreadMessageLike } from "@assistant-ui/react";

import { hasTodoArrayArgsText, leadingQuestion, parseJsonObject } from "../../lib/acpArgs";
import { clearHistoryProjection, lastClearIndex } from "../../lib/acpHistoryWindow";
import type { ActivityRow, ToolCall, ToolOutputBlock } from "../../lib/acpTypes";
import { classifyMcp } from "../../lib/mcpClassify";
import { pickToolPresentation } from "../../lib/toolPresentation";
import { type AgentProfile, DEFAULT_AGENT_PROFILE } from "../../lib/agentProfile";

/** Synthetic part for a subagent Task with its child tool calls. */
export const SUBAGENT_TASK_NAME = "_aoe_subagent_task";
/** Synthetic part for a folded run of tool calls. */
export const TOOL_GROUP_NAME = "_aoe_tool_group";
/** Data part for the images in an agent message. */
export const MESSAGE_MEDIA_NAME = "aoe-media";
/** Synthetic part for a folded run of todo snapshots. */
export const TODO_GROUP_NAME = "_aoe_todo_group";

/** The label on a user row whose send got no answer: the Daemon may still run it, and a resend would be a new prompt. */
export const UNCONFIRMED_SEND = "Not confirmed: it may still run. Check before sending it again.";
/** On a stored prompt the Daemon handed over without learning what came of it. */
export const OUTCOME_UNKNOWN = "Outcome unknown: the agent may have acted on it.";

/** Fewer than three items (calls plus thoughts) in a row stay inline; three or more fold, given two calls. */
const TOOL_GROUP_MIN_RUN = 3;

/** React key for the fold point: the last `/clear` id, "none" before one, "all" when unfolded. */
export function clearFoldGeneration(rows: readonly ActivityRow[], showClearedTurns: boolean): string {
  if (showClearedTurns) return "all";
  const projected = clearHistoryProjection(rows);
  const i = lastClearIndex(projected);
  return i < 0 ? "none" : projected[i]!.id;
}

function parseDate(iso: string): Date | undefined {
  const d = new Date(iso);
  return Number.isFinite(d.getTime()) ? d : undefined;
}

/** When a row's message was sent. Imported history has no such time, so it gets an invalid date:
 *  assistant-ui fills a missing one with the current time. */
function sentAt(row: ActivityRow): Date | undefined {
  return row.imported ? new Date(NaN) : parseDate(row.at);
}

/** Rows rendered as an assistant blockquote callout, by kind. */
const CALLOUTS: Partial<Record<ActivityRow["kind"], (text: string) => string>> = {
  session_cleared: (text) => `> ⚠️ **Conversation cleared**; ${text.replace(/^Conversation cleared,?\s*/, "")}`,
  // Earlier versions recorded resets when a provider rejected a saved session.
  context_reset: (text) => `> ⚠️ **Conversation context reset**; ${text}`,
  compacted: (text) => `> ⚠️ **Conversation compacted**; ${text.replace(/^Conversation compacted[;,]?\s*/, "")}`,
  // The banner is capped and retired by the next prompt, so history lives here.
  advisory: (text) => `> ℹ️ **Notice**; ${text}`,
  summary: (text) =>
    `> 📝 **Summary of conversation so far**\n>\n${text
      .split("\n")
      .map((line) => `> ${line}`)
      .join("\n")}`,
};

const rowMessages = new WeakMap<ActivityRow, ThreadMessageLike>();
const runningMessages = new WeakMap<ThreadMessageLike, ThreadMessageLike>();
type AssistantMessageCache = Map<
  ActivityRow,
  {
    rows: readonly ActivityRow[];
    todosEnabled: boolean;
    profile: AgentProfile;
    tail: boolean;
    message: ThreadMessageLike;
  }
>;

export type ActivityMessageConverter = (
  rows: readonly ActivityRow[],
  visiblyBusy: boolean,
  showClearedTurns?: boolean,
  todosEnabled?: boolean,
  profile?: AgentProfile,
  splitUnpromptedTurns?: boolean,
) => ThreadMessageLike[];

/** Each mounted view keeps only its current projection, not every overlapping history window. */
export function createActivityMessageConverter(): ActivityMessageConverter {
  let previous: AssistantMessageCache = new Map();

  return function convertActivityMessages(
    rows: readonly ActivityRow[],
    visiblyBusy: boolean,
    showClearedTurns = false,
    todosEnabled = true,
    profile: AgentProfile = DEFAULT_AGENT_PROFILE,
    splitUnpromptedTurns = false,
  ): ThreadMessageLike[] {
    const next: AssistantMessageCache = new Map();
    // Turns before the last /clear are forgotten by the model, so they fold by default.
    const projected = clearHistoryProjection(rows);
    const start = showClearedTurns ? -1 : lastClearIndex(projected);
    // Keep routing open for background children whose parent is in an earlier message.
    const messages: (ThreadMessageLike | AssistantRows)[] = [];
    let currentAssistant: AssistantRows | null = null;
    const builderByToolId = new Map<string, AssistantRows>();
    let unpromptedTurn: number | undefined;
    const flushAssistant = () => {
      if (!currentAssistant) return;
      messages.push(currentAssistant);
      currentAssistant = null;
    };
    const pushRow = (row: ActivityRow, message: ThreadMessageLike) => {
      flushAssistant();
      rowMessages.set(row, message);
      messages.push(message);
    };
    const pushUser = (
      row: ActivityRow,
      content: ThreadMessageLike["content"],
      extra: Partial<ThreadMessageLike> = {},
    ) => {
      pushRow(row, { id: row.id, role: "user", content, ...extra, createdAt: sentAt(row) });
    };
    const withCustom = (key: string, value: unknown) => ({
      metadata: value ? { custom: { [key]: value } } : undefined,
    });

    for (let i = Math.max(0, start); i < projected.length; i++) {
      const row = projected[i]!;
      const cached = rowMessages.get(row);
      if (cached) {
        flushAssistant();
        messages.push(cached);
        continue;
      }
      const callout = CALLOUTS[row.kind];
      if (callout) {
        pushRow(row, {
          id: `assistant-${row.id}`,
          role: "assistant",
          content: [{ type: "text", text: callout(row.text) }],
          createdAt: sentAt(row),
        });
        continue;
      }
      // Rendered collapsed by `AssistantText`; summaries run to thousands of chars.
      if (row.kind === "compaction_summary") {
        // Empty until the summary arrives; the row only anchors its position.
        if (!row.text) continue;
        pushRow(row, {
          id: `assistant-${row.id}`,
          role: "assistant",
          content: [{ type: "text", text: row.text }],
          createdAt: sentAt(row),
          ...withCustom("compactionSummary", true),
        });
        continue;
      }
      if (row.kind === "user_prompt") {
        // Images become image parts; other attachments become file parts.
        // Attachments lead so the user bubble shows them above the message text.
        const parts = [
          ...(row.attachments ?? []).map((att) =>
            att.kind === "image"
              ? { type: "image" as const, image: att.url, filename: att.name }
              : {
                  type: "file" as const,
                  data: att.url,
                  mimeType: att.mimeType,
                  filename: att.name ?? att.kind,
                  sourceType: "url" as const,
                },
          ),
          ...(row.text ? [{ type: "text" as const, text: row.text }] : []),
        ];
        // An image part holds no size, so sizes ride here by URL; one URL means the same bytes, so the same size.
        const attachmentSizes = row.attachments?.length
          ? Object.fromEntries(row.attachments.map((att) => [att.url, att.size]))
          : undefined;
        pushUser(row, parts.length > 0 ? parts : [{ type: "text", text: "" }], {
          metadata:
            row.originPlugin ||
            row.originSession ||
            row.notSent ||
            row.neverSent ||
            row.unconfirmed ||
            row.outcomeUnknown ||
            attachmentSizes
              ? {
                  custom: {
                    originPlugin: row.originPlugin,
                    originSession: row.originSession,
                    notSent: row.notSent,
                    neverSent: row.neverSent,
                    unconfirmed: row.unconfirmed,
                    outcomeUnknown: row.outcomeUnknown,
                    attachmentsNotKept: row.attachmentsNotKept,
                    sendFailure: row.sendFailure,
                    promptSeq: row.promptSeq,
                    browserLabel: row.browserLabel,
                    attachmentSizes,
                  },
                }
              : undefined,
        });
        continue;
      }
      // Structured payloads ride on metadata so the user card renders without parsing text.
      if (row.kind === "elicitation_answered") {
        pushUser(row, [{ type: "text", text: row.text }], withCustom("elicitationAnswers", row.elicitationAnswers));
        continue;
      }
      if (row.kind === "user_diff_comments") {
        pushUser(row, [{ type: "text", text: row.text }], withCustom("diffComments", row.diffComments));
        continue;
      }

      // With message times on, a Turn no prompt opened starts its own message, so it gets its own time.
      if (splitUnpromptedTurns && row.unpromptedTurn !== undefined && row.unpromptedTurn !== unpromptedTurn) {
        unpromptedTurn = row.unpromptedTurn;
        flushAssistant();
      }
      if (row.kind === "tool_start" && row.tool) {
        const parentId = row.tool.parent_tool_call_id;
        const parentBuilder = parentId ? builderByToolId.get(parentId) : undefined;
        // A sub-agent call whose card is outside these rows is never a row of its own.
        if (parentId && !parentBuilder) continue;
        const builder = parentBuilder ?? (currentAssistant ??= new AssistantRows());
        builder.rows.push(row);
        builderByToolId.set(row.tool.id, builder);
      } else if (row.kind === "tool_complete" || row.kind === "tool_error" || row.kind === "tool_stopped") {
        const toolCallId = row.toolCallId ?? row.id.replace(/^(done|stopped)-/, "");
        // Its call is outside these rows (cut by the window, or a hidden sub-agent call).
        const builder = builderByToolId.get(toolCallId);
        if (!builder) continue;
        builder.rows.push(row);
      } else {
        (currentAssistant ??= new AssistantRows()).rows.push(row);
      }
    }
    flushAssistant();

    const built = messages.map((m, i) =>
      m instanceof AssistantRows
        ? m.build(previous, next, todosEnabled, profile, visiblyBusy && i === messages.length - 1)
        : m,
    );
    previous = next;
    const last = built[built.length - 1];
    if (visiblyBusy && last?.role === "assistant" && last.status?.type !== "running") {
      let running = runningMessages.get(last);
      if (!running) {
        running = { ...last, status: { type: "running" } };
        runningMessages.set(last, running);
      }
      built[built.length - 1] = running;
    }
    return built;
  };
}

class AssistantRows {
  readonly rows: ActivityRow[] = [];

  build(
    previous: AssistantMessageCache,
    next: AssistantMessageCache,
    todosEnabled: boolean,
    profile: AgentProfile,
    tail: boolean,
  ): ThreadMessageLike {
    const first = this.rows[0]!;
    const cached = previous.get(first);
    if (
      cached &&
      cached.todosEnabled === todosEnabled &&
      cached.profile === profile &&
      cached.tail === tail &&
      cached.rows.length === this.rows.length &&
      this.rows.every((row, i) => row === cached.rows[i])
    ) {
      next.set(first, cached);
      return cached.message;
    }
    const builder = new AssistantBuilder(first);
    for (const row of this.rows) {
      if (row.kind === "tool_start" && row.tool) {
        builder.appendToolCall(row, row.tool);
      } else if (row.kind === "tool_complete" || row.kind === "tool_error" || row.kind === "tool_stopped") {
        builder.completeToolCall(
          row.toolCallId ?? row.id.replace(/^(done|stopped)-/, ""),
          row.kind === "tool_error",
          row.kind === "tool_stopped",
          row.text,
          row.at,
          row.asyncSubagent ?? false,
          row.output,
          row.outputRedacted,
        );
      } else if (row.kind === "thinking") {
        builder.appendReasoning(row.text, row.messageStart);
      } else if (row.kind === "message" && row.output) {
        builder.appendMedia(row.output);
      } else {
        builder.appendText(row.text, row.messageStart);
      }
    }
    const message = builder.build(todosEnabled, profile, tail);
    next.set(first, { rows: this.rows, todosEnabled, profile, tail, message });
    return message;
  }
}

type ToolResult = {
  content: string;
  endedAt?: string;
  stopped?: boolean;
  async?: boolean;
  outputRedacted?: boolean;
  /** Image, audio, link and resource blocks, which `content` does not carry. */
  output?: ToolOutputBlock[];
};

// Loose part shape, cast at build time; the renderer parses argsText itself.
type DraftPart =
  | { type: "text"; text: string }
  | { type: "reasoning"; text: string }
  // assistant-ui's own image part refuses http uris and has no placeholder.
  | { type: `data-${typeof MESSAGE_MEDIA_NAME}`; data: ToolOutputBlock[] }
  | {
      type: "tool-call";
      toolCallId: string;
      toolName: string;
      argsText: string;
      result?: ToolResult;
      isError?: boolean;
    };
type ToolPart = Extract<DraftPart, { type: "tool-call" }>;

const initialToolParts = new WeakMap<ToolCall | ActivityRow, ToolPart>();

class AssistantBuilder {
  private id: string;
  private createdAt?: Date;
  private parts: DraftPart[] = [];
  /** Subagent children, kept out of `parts` so they never split the text around them. */
  private children: ToolPart[] = [];
  /** A new agent message opened, possibly on an empty row, so the next text starts a paragraph. */
  private paragraphBreak = false;

  constructor(row: ActivityRow) {
    this.id = `assistant-${row.id}`;
    this.createdAt = sentAt(row);
  }

  appendText(text: string, messageStart = false) {
    if (messageStart) this.paragraphBreak = true;
    if (!text) return;
    const last = this.parts[this.parts.length - 1];
    if (last && last.type === "text") last.text += this.paragraphBreak ? `\n\n${text}` : text;
    else this.parts.push({ type: "text", text });
    this.paragraphBreak = false;
  }

  appendMedia(blocks: ToolOutputBlock[]) {
    this.parts.push({ type: `data-${MESSAGE_MEDIA_NAME}`, data: blocks });
    this.paragraphBreak = false;
  }

  /** Adjacent thinking rows join one part unless a new thought starts. */
  appendReasoning(text: string, thoughtStart = false) {
    if (!text) return;
    const last = this.parts[this.parts.length - 1];
    if (!thoughtStart && last && last.type === "reasoning") last.text += text;
    else this.parts.push({ type: "reasoning", text });
  }

  /** assistant-ui parts carry no timestamps or titles, so they travel as namespaced args. */
  appendToolCall(row: ActivityRow, tool: ToolCall) {
    // Partial output belongs to the row, not the tool metadata shared across patches.
    const key = row.output?.length ? row : tool;
    let part = initialToolParts.get(key);
    if (!part) {
      part = this.toolPart(tool, row.output);
      initialToolParts.set(key, part);
    }
    (tool.parent_tool_call_id ? this.children : this.parts).push(part);
  }

  private toolPart(tool: ToolCall, output?: ToolOutputBlock[]): ToolPart {
    const parsed = parseJsonObject(tool.args_preview, true);
    const argsObj = parsed ?? {};
    // Model-supplied `_aoe_*` keys must not pass as server bookkeeping.
    for (const key of Object.keys(argsObj)) if (key.startsWith("_aoe_")) delete argsObj[key];
    // A cut preview is dropped here, so its leading question, which titles a question call, travels on.
    const question = parsed ? null : leadingQuestion(tool.args_preview);
    if (question) argsObj._aoe_question = question;
    if (tool.name) argsObj._aoe_title = tool.name;
    if (tool.started_at) argsObj._aoe_started_at = tool.started_at;
    if (tool.parent_tool_call_id) argsObj._aoe_parent_tool_call_id = tool.parent_tool_call_id;
    // The wire name survives later retitles, so subagent launches stay recognisable.
    if (tool.raw_name) argsObj._aoe_raw_tool_name = tool.raw_name;
    if (tool.memory_recall) argsObj._aoe_memory_recall = tool.memory_recall;
    if (tool.tool_presentation) argsObj._aoe_tool_presentation = tool.tool_presentation;
    // `args_preview` is cut at ingest, so an oversized Task prompt only survives here.
    if (tool.prompt) argsObj._aoe_prompt = tool.prompt;
    if (tool.diffs?.length) argsObj._aoe_diffs = tool.diffs;
    // Streamed output is not a tool result; keep the part open until a real terminal arrives.
    if (output?.length) argsObj._aoe_partial_output = output;
    return {
      type: "tool-call",
      toolCallId: tool.id,
      toolName: tool.kind || "other",
      argsText: JSON.stringify(argsObj),
    };
  }

  completeToolCall(
    toolCallId: string,
    isError: boolean,
    stopped: boolean,
    resultText: string,
    endedAt: string,
    async: boolean,
    output?: ToolOutputBlock[],
    outputRedacted?: boolean,
  ) {
    let parts = this.parts;
    let index = parts.findIndex((p) => p.type === "tool-call" && p.toolCallId === toolCallId);
    if (index < 0) {
      parts = this.children;
      index = parts.findIndex((p) => p.type === "tool-call" && p.toolCallId === toolCallId);
    }
    if (index < 0) return;
    const part = parts[index] as ToolPart;
    // A text block repeats `content`, except an embedded terminal's placeholder.
    const media = output?.filter((block) => block.kind !== "text" || !resultText.includes(block.text));
    parts[index] = {
      ...part,
      result: {
        content: resultText,
        endedAt,
        stopped: stopped || undefined,
        async: async || undefined,
        outputRedacted: outputRedacted || undefined,
        ...(media?.length ? { output: media } : {}),
      },
      isError: isError || undefined,
    };
  }

  /** `tail` marks the thread's last message while the agent is busy, whose trailing run may still grow. */
  build(todosEnabled: boolean, profile: AgentProfile = DEFAULT_AGENT_PROFILE, tail = false): ThreadMessageLike {
    const grouped = collapseToolRuns(
      collapseSubagents(this.parts, this.children, profile),
      todosEnabled,
      profile,
      tail,
    );
    return {
      id: this.id,
      role: "assistant",
      content: (grouped.length ? grouped : [{ type: "text", text: "" }]) as ThreadMessageLike["content"],
      createdAt: this.createdAt,
      ...(tail ? { status: { type: "running" as const } } : {}),
    };
  }
}

function argString(argsText: string, key: string): string | null {
  const v = parseJsonObject(argsText)?.[key];
  return typeof v === "string" && v !== "" ? v : null;
}

function isTodoWriteArgsText(argsText: string, todosEnabled: boolean, kind: string, profile: AgentProfile): boolean {
  const name = parseJsonObject(argsText)?._aoe_title;
  const mcpCall = { id: "", name: typeof name === "string" ? name : "", kind, args_preview: argsText, started_at: "" };
  if (classifyMcp(mcpCall, profile).isMcp) return false;
  const role = pickToolPresentation(null, argsText)?.role;
  if (role === "todo_list" && kind === "other") return hasTodoArrayArgsText(argsText);
  if (role || !todosEnabled) return false;
  const title = parseJsonObject(argsText)?._aoe_title;
  return (typeof title === "string" && title.startsWith("Update TODOs")) || hasTodoArrayArgsText(argsText);
}

/** The verbatim child payload group renderers rebuild cards from. */
const childPayload = (p: ToolPart) => ({
  toolCallId: p.toolCallId,
  toolName: p.toolName,
  argsText: p.argsText,
  result: p.result,
  isError: p.isError,
});

function subagentPart(parent: ToolPart, children: ToolPart[], async?: true): ToolPart {
  return {
    type: "tool-call",
    toolCallId: `subagent-${parent.toolCallId}`,
    toolName: SUBAGENT_TASK_NAME,
    argsText: JSON.stringify({ parent: childPayload(parent), children: children.map(childPayload), async }),
  };
}

/** Fold each subagent into one synthetic part: a parent with inline children
 *  (linked by `_aoe_parent_tool_call_id`), an async launch, or a profile-declared
 *  off-protocol subagent tool. */
function collapseSubagents(parts: DraftPart[], routedChildren: ToolPart[], profile: AgentProfile): DraftPart[] {
  const toolParts = [...parts.filter((p): p is ToolPart => p.type === "tool-call"), ...routedChildren];
  const presentIds = new Set(toolParts.map((p) => p.toolCallId));
  const childrenByParent = new Map<string, ToolPart[]>();
  for (const p of toolParts) {
    const parentId = argString(p.argsText, "_aoe_parent_tool_call_id");
    if (parentId && presentIds.has(parentId)) {
      childrenByParent.set(parentId, [...(childrenByParent.get(parentId) ?? []), p]);
    }
  }
  const children = new Set([...childrenByParent.values()].flat());
  const out: DraftPart[] = [];
  for (const p of parts) {
    if (p.type !== "tool-call") {
      out.push(p);
    } else if (children.has(p)) {
      continue;
    } else if (p.result?.async) {
      out.push(subagentPart(p, [], true));
    } else if (childrenByParent.has(p.toolCallId)) {
      out.push(subagentPart(p, childrenByParent.get(p.toolCallId)!));
    } else if (profile.subagent_tool_names.includes(argString(p.argsText, "_aoe_raw_tool_name") ?? "")) {
      out.push(subagentPart(p, []));
    } else {
      out.push(p);
    }
  }
  return out;
}

/** Thinking inside a group, placed before the child at index `before`; `before` equal to the child count means after the last one. */
export interface GroupReasoning {
  before: number;
  text: string;
}

/** Fold every stretch of consecutive tool calls and thinking between text into
 *  one group, however long. The generic group carries the thinking as
 *  `reasoning`, so it renders where it happened, before, between or after the
 *  calls. Group ids anchor on the first call so a growing stretch keeps its
 *  cards and expand state. With `tail`, the trailing stretch stays flat until
 *  later content or the end of the turn closes it, so cards the reader has
 *  open do not fold away mid-turn. A todo update or sub-agent card stays inline
 *  and splits the stretch; each side folds on its own. */
function collapseToolRuns(
  parts: DraftPart[],
  todosEnabled: boolean,
  profile: AgentProfile,
  tail: boolean,
): DraftPart[] {
  const out: DraftPart[] = [];
  let run: DraftPart[] = [];
  const group = (toolName: string, prefix: string, children: ToolPart[], reasoning?: GroupReasoning[]) =>
    out.push({
      type: "tool-call",
      toolCallId: `${prefix}-${children[0]!.toolCallId}`,
      toolName,
      argsText: JSON.stringify({ children: children.map(childPayload), ...(reasoning?.length ? { reasoning } : {}) }),
    });
  const flushRun = (closed: boolean) => {
    const tools = run.filter((p): p is ToolPart => p.type === "tool-call");
    const isTodo = (p: ToolPart) => isTodoWriteArgsText(p.argsText, todosEnabled, p.toolName, profile);
    if (!closed) {
      out.push(...run);
    } else if (tools.length >= TOOL_GROUP_MIN_RUN && tools.every(isTodo)) {
      let todos: ToolPart[] = [];
      const flushTodos = () => {
        if (todos.length >= TOOL_GROUP_MIN_RUN) group(TODO_GROUP_NAME, "todogroup", todos);
        else out.push(...todos);
        todos = [];
      };
      for (const p of run) {
        if (p.type === "tool-call") {
          todos.push(p);
        } else {
          flushTodos();
          out.push(p);
        }
      }
      flushTodos();
    } else {
      let segment: DraftPart[] = [];
      const foldSegment = () => {
        const calls = segment.filter((p): p is ToolPart => p.type === "tool-call");
        if (calls.length >= 2 && segment.length >= TOOL_GROUP_MIN_RUN) {
          const reasoning: GroupReasoning[] = [];
          let before = 0;
          for (const p of segment) {
            if (p.type === "tool-call") before++;
            else if (p.type === "reasoning") reasoning.push({ before, text: p.text });
          }
          group(TOOL_GROUP_NAME, "group", calls, reasoning);
        } else {
          out.push(...segment);
        }
        segment = [];
      };
      for (const p of run) {
        if (p.type === "tool-call" && (p.toolName === SUBAGENT_TASK_NAME || isTodo(p))) {
          foldSegment();
          out.push(p);
        } else {
          segment.push(p);
        }
      }
      foldSegment();
    }
    run = [];
  };
  for (const part of parts) {
    if (part.type === "tool-call" || part.type === "reasoning") {
      run.push(part);
    } else {
      flushRun(true);
      out.push(part);
    }
  }
  flushRun(!tail);
  return out;
}
