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

/**
 * The call/result pairs that actually completed. An aborted turn or a
 * budget-stopped step can stream a call whose result never arrives, and a
 * provider rejects the next prompt over an unanswered tool call.
 */
export interface CompletedToolRound {
  calls: RecordedToolCall[];
  results: RecordedToolResult[];
}

export function completedToolRound(
  calls: RecordedToolCall[],
  results: RecordedToolResult[],
): CompletedToolRound {
  const answered = new Set(results.map((result) => result.toolCallId));
  const asked = new Set(calls.map((call) => call.toolCallId));
  return {
    calls: calls.filter((call) => answered.has(call.toolCallId)),
    results: results.filter((result) => asked.has(result.toolCallId)),
  };
}

/** One tool result, paired with the call it answers. */
export interface RecordedToolResult {
  toolCallId: string;
  toolName: string;
  output: unknown;
  failed: boolean;
}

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
