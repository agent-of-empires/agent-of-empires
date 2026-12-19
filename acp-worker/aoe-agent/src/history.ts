/**
 * Turn history for the model across ACP prompts.
 *
 * The ACP loop streams tool calls and their results to the client, but only
 * the assistant's text was kept in `session.messages`, so the next prompt
 * carried no record of what the session read, ran, or edited. A follow-up
 * then re-explored the repository from scratch. These helpers build the
 * assistant and tool messages that keep that record valid for the provider.
 *
 * Its own module so it is testable: `index.ts` calls `main()` at module
 * scope.
 */

/** One tool call the model asked for during a turn. */
export interface RecordedToolCall {
  toolCallId: string;
  toolName: string;
  input: unknown;
  /** True when the SDK rejected the call's arguments against the schema. */
  invalid?: boolean;
}

/** One tool result, paired with the call it answers. */
export interface RecordedToolResult {
  toolCallId: string;
  toolName: string;
  output: unknown;
  failed: boolean;
}

/**
 * One streamed event of a turn, tagged with the SDK step that produced it.
 * A step is one model call: its text and the calls that call made.
 */
export type TurnEvent =
  | { kind: "text"; step: number; text: string }
  | { kind: "call"; step: number; call: RecordedToolCall }
  | { kind: "result"; step: number; result: RecordedToolResult };

export interface AssistantHistoryPart {
  type: "text" | "tool-call";
  text?: string;
  toolCallId?: string;
  toolName?: string;
  input?: unknown;
}

export interface ToolHistoryPart {
  type: "tool-result";
  toolCallId: string;
  toolName: string;
  output: { type: "json" | "error-text"; value: unknown };
}

/**
 * A single tool result or input string larger than this is replaced by a
 * preview. Every stored result is resent on each prompt, so a few large Reads
 * would otherwise carry the session past the model's context window.
 */
export const MAX_TOOL_OUTPUT_CHARS = 4000;

/** How many of the most recent tool steps keep their full output. */
export const TOOL_STEPS_KEPT = 8;

/**
 * Assistant message carrying the turn's reply text and the calls it made.
 * Returns null when the turn produced neither, since a provider rejects an
 * assistant message with empty content.
 */
export function assistantMessage(
  text: string,
  calls: RecordedToolCall[],
): { role: "assistant"; content: AssistantHistoryPart[] } | null {
  const content: AssistantHistoryPart[] = [];
  if (text) content.push({ type: "text", text });
  for (const call of calls) {
    content.push({
      type: "tool-call",
      toolCallId: call.toolCallId,
      toolName: call.toolName,
      input: boundInput(call.input),
    });
  }
  return content.length ? { role: "assistant", content } : null;
}

/** A message this module adds to the conversation. */
export type HistoryMessage =
  | { role: "assistant"; content: AssistantHistoryPart[] }
  | { role: "tool"; content: ToolHistoryPart[] };

/**
 * Assistant and tool messages for one turn, one pair per tool step, so the
 * next prompt keeps the order in which the turn read, ran and concluded.
 *
 * A step is one assistant message (its text and the calls it made) followed
 * by the tool message answering those calls. A call that a cut-off turn never
 * answered, or whose input failed the tool's schema, is dropped along with
 * its result: a provider rejects an unanswered call, and replaying an
 * unvalidated input would feed the model a call that never ran.
 */
export function turnMessages(events: TurnEvent[]): HistoryMessage[] {
  const steps = new Map<
    number,
    {
      text: string;
      calls: RecordedToolCall[];
      results: RecordedToolResult[];
    }
  >();
  for (const event of events) {
    let step = steps.get(event.step);
    if (!step) {
      step = { text: "", calls: [], results: [] };
      steps.set(event.step, step);
    }
    if (event.kind === "text") step.text += event.text;
    else if (event.kind === "call") step.calls.push(event.call);
    else step.results.push(event.result);
  }

  const messages: HistoryMessage[] = [];
  for (const step of steps.values()) {
    const answered = new Set(step.results.map((result) => result.toolCallId));
    const calls = step.calls.filter(
      (call) => answered.has(call.toolCallId) && isReplayable(call),
    );
    const asked = new Set(calls.map((call) => call.toolCallId));
    const assistant = assistantMessage(step.text, calls);
    if (assistant) messages.push(assistant);
    const tool = toolMessage(
      step.results.filter((result) => asked.has(result.toolCallId)),
    );
    if (tool) messages.push(tool);
  }
  return messages;
}

/**
 * A tool call is worth replaying only when its input reached the tool. The
 * SDK reports a schema failure as a `tool-error` whose input is the raw
 * argument text, or marks the call `invalid`; every tool here takes an object.
 */
function isReplayable(call: RecordedToolCall): boolean {
  const input: unknown = call.input;
  return (
    call.invalid !== true &&
    typeof input === "object" &&
    input !== null &&
    !Array.isArray(input)
  );
}

/**
 * Tool message answering each recorded call. Every assistant tool call needs
 * a result before the next prompt, or the provider rejects the history.
 */
export function toolMessage(
  results: RecordedToolResult[],
): { role: "tool"; content: ToolHistoryPart[] } | null {
  if (!results.length) return null;
  return {
    role: "tool",
    content: results.map((result) => ({
      type: "tool-result",
      toolCallId: result.toolCallId,
      toolName: result.toolName,
      output: result.failed
        ? { type: "error-text", value: clip(String(result.output)) }
        : { type: "json", value: bound(result.output) },
    })),
  };
}

/** A stored message, whichever module built it. */
export interface StoredMessage {
  role: string;
  content: unknown;
}

/**
 * Replace the output of every tool result older than the last `keepLast`
 * tool steps with a short note, and compact the matching old tool-call
 * inputs, so a long session keeps a bounded context.
 * Returns a new array; the caller replaces its own list.
 */
export function elideOldToolOutput<T extends StoredMessage>(
  messages: T[],
  keepLast = TOOL_STEPS_KEPT,
): T[] {
  const toolIndexes: number[] = [];
  messages.forEach((message, index) => {
    if (message.role === "tool") toolIndexes.push(index);
  });
  const keep = new Set(toolIndexes.slice(-keepLast));
  const elideCallAssistants = new Set<number>();
  for (const toolIndex of toolIndexes) {
    if (keep.has(toolIndex)) continue;
    for (let i = toolIndex - 1; i >= 0; i -= 1) {
      if (messages[i].role === "assistant") {
        elideCallAssistants.add(i);
        break;
      }
      if (messages[i].role === "tool") break;
    }
  }
  return messages.map((message, index) => {
    if (message.role === "tool") {
      if (keep.has(index)) return message;
      return {
        ...message,
        content: (message.content as ToolHistoryPart[]).map((part) => ({
          ...part,
          output:
            part.output.type === "error-text"
              ? { type: "error-text" as const, value: "[elided]" }
              : { type: "json" as const, value: { elided: "[elided]" } },
        })),
      };
    }
    if (message.role === "assistant" && elideCallAssistants.has(index)) {
      if (!Array.isArray(message.content)) return message;
      const parts = message.content as AssistantHistoryPart[];
      if (!parts.some((part) => part.type === "tool-call")) return message;
      return {
        ...message,
        content: parts.map((part) =>
          part.type === "tool-call"
            ? { ...part, input: elideInput(part.input) }
            : part,
        ),
      };
    }
    return message;
  });
}

/** Keep a string under the cap by cutting it at the cap and marking the cut. */
function clip(text: string): string {
  return text.length <= MAX_TOOL_OUTPUT_CHARS
    ? text
    : `${text.slice(0, MAX_TOOL_OUTPUT_CHARS)} [truncated]`;
}

/** Replace a large value by a preview, so one result cannot flood the context. */
function bound(value: unknown): unknown {
  const text = typeof value === "string" ? value : (JSON.stringify(value) ?? "");
  if (text.length <= MAX_TOOL_OUTPUT_CHARS) return value;
  return {
    elided: "[truncated]",
    chars: text.length,
    preview: text.slice(0, 1000),
  };
}

/** Keep a large string field under the cap, preserving the other fields. */
function boundInput(value: unknown): unknown {
  if (!value || typeof value !== "object" || Array.isArray(value)) return value;
  let changed = false;
  const out: Record<string, unknown> = {};
  for (const [key, item] of Object.entries(value)) {
    if (typeof item === "string" && item.length > MAX_TOOL_OUTPUT_CHARS) {
      changed = true;
      out[key] = clip(item);
    } else {
      out[key] = item;
    }
  }
  return changed ? out : value;
}

/** Replace an old tool-call input, keeping any path for context. */
function elideInput(value: unknown): unknown {
  if (!value || typeof value !== "object" || Array.isArray(value)) {
    return { elided: "[elided]" };
  }
  const path = (value as { path?: unknown }).path;
  return typeof path === "string"
    ? { path, elided: "[elided]" }
    : { elided: "[elided]" };
}
