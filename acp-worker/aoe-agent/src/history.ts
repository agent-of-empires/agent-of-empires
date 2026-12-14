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
}

/** One tool result, paired with the call it answers. */
export interface RecordedToolResult {
  toolCallId: string;
  toolName: string;
  output: unknown;
  failed: boolean;
}

/** One streamed event of a turn, in the order the model produced it. */
export type TurnEvent =
  | { kind: "text"; text: string }
  | { kind: "call"; call: RecordedToolCall }
  | { kind: "result"; result: RecordedToolResult };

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
      input: call.input,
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
 * by the tool message answering those calls. A call a cut-off turn never
 * answered is dropped: a provider rejects an unanswered tool call.
 */
export function turnMessages(events: TurnEvent[]): HistoryMessage[] {
  const messages: HistoryMessage[] = [];
  let text = "";
  let calls: RecordedToolCall[] = [];
  let results: RecordedToolResult[] = [];

  const flushStep = () => {
    const answered = new Set(results.map((result) => result.toolCallId));
    const keptCalls = calls.filter((call) => answered.has(call.toolCallId));
    const asked = new Set(keptCalls.map((call) => call.toolCallId));
    const assistant = assistantMessage(text, keptCalls);
    if (assistant) messages.push(assistant);
    const tool = toolMessage(
      results.filter((result) => asked.has(result.toolCallId)),
    );
    if (tool) messages.push(tool);
    text = "";
    calls = [];
    results = [];
  };

  for (const event of events) {
    switch (event.kind) {
      case "text":
        // Text after a tool result opens the next step.
        if (results.length) flushStep();
        text += event.text;
        break;
      case "call":
        if (results.length) flushStep();
        calls.push(event.call);
        break;
      case "result":
        results.push(event.result);
        break;
    }
  }
  // The last step, which the stream never closes with a following call.
  flushStep();
  return messages;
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
        ? { type: "error-text", value: String(result.output) }
        : { type: "json", value: result.output },
    })),
  };
}
