/** Native-ID-scoped conversation history within the AoE instance artifact directory. */
import { constants } from "node:fs";
import { mkdir, open, readFile } from "node:fs/promises";
import { join } from "node:path";
import type { ModelMessage } from "ai";

function transcriptPath(dir: string, sessionId: string): string {
  if (!/^[a-f0-9]{32}$/.test(sessionId)) {
    throw new Error("Invalid aoe-agent session ID");
  }
  return join(dir, `aoe-agent-${sessionId}.jsonl`);
}

/** Publish even an empty conversation before acknowledging session/new. */
export async function createTranscript(
  dir: string,
  sessionId: string,
): Promise<void> {
  const path = transcriptPath(dir, sessionId);
  await mkdir(dir, { recursive: true });
  const file = await open(path, "wx", 0o600);
  try {
    await file.sync();
  } finally {
    await file.close();
  }
  const directory = await open(dir, "r");
  try {
    await directory.sync();
  } finally {
    await directory.close();
  }
}

interface TurnMessage {
  role: "user" | "assistant";
  content: string;
}

/** Append only to the conversation created for this native ID. */
export async function appendTurn(
  dir: string,
  sessionId: string,
  user: string,
  assistant: string,
): Promise<void> {
  await appendHistory(dir, sessionId, [
    { role: "user", content: user } satisfies TurnMessage,
    { role: "assistant", content: assistant } satisfies TurnMessage,
  ]);
}

/** Append model messages in order to the conversation created for this native ID. */
export async function appendHistory(
  dir: string,
  sessionId: string,
  messages: ModelMessage[],
): Promise<void> {
  if (!messages.length) return;
  const lines = messages.map((message) => JSON.stringify(message)).join("\n");
  const file = await open(
    transcriptPath(dir, sessionId),
    constants.O_WRONLY | constants.O_APPEND,
  );
  try {
    await file.writeFile(lines + "\n");
  } finally {
    await file.close();
  }
}

/** Skip malformed records and an incomplete trailing turn; missing IDs fail. */
export async function loadTranscript(
  dir: string,
  sessionId: string,
): Promise<ModelMessage[]> {
  const raw = await readFile(transcriptPath(dir, sessionId), "utf8");

  const messages: ModelMessage[] = [];
  for (const line of raw.split("\n")) {
    const trimmed = line.trim();
    if (!trimmed) continue;
    let parsed: unknown;
    try {
      parsed = JSON.parse(trimmed);
    } catch {
      continue;
    }
    if (isTranscriptMessage(parsed)) messages.push(parsed);
  }

  while (messages.length > 0) {
    const last = messages[messages.length - 1];
    if (last.role === "user") {
      messages.pop();
      continue;
    }
    if (last.role === "assistant" && hasUnansweredToolCall(last)) {
      messages.pop();
      continue;
    }
    if (last.role === "tool" && !followsMatchingCall(messages)) {
      messages.pop();
      continue;
    }
    break;
  }
  return messages;
}

function isTranscriptMessage(value: unknown): value is ModelMessage {
  if (typeof value !== "object" || value === null) return false;
  const role = (value as { role?: unknown }).role;
  const content = (value as { content?: unknown }).content;
  if (typeof content === "string") {
    return role === "user" || role === "assistant";
  }
  if (!Array.isArray(content) || content.length === 0) return false;
  if (role !== "assistant" && role !== "tool") return false;
  return content.every((part) => partType(part) !== null);
}

function partType(part: unknown): string | null {
  if (typeof part !== "object" || part === null) return null;
  const type = (part as { type?: unknown }).type;
  return typeof type === "string" ? type : null;
}

function partIds(message: ModelMessage, type: "tool-call" | "tool-result"): Set<string> {
  const ids = new Set<string>();
  if (!Array.isArray(message.content)) return ids;
  for (const part of message.content as unknown[]) {
    if (partType(part) !== type) continue;
    const id = (part as { toolCallId?: unknown }).toolCallId;
    if (typeof id === "string") ids.add(id);
  }
  return ids;
}

function hasUnansweredToolCall(message: ModelMessage): boolean {
  return partIds(message, "tool-call").size > 0;
}

function followsMatchingCall(messages: ModelMessage[]): boolean {
  const previous = messages[messages.length - 2];
  if (!previous || previous.role !== "assistant") return false;
  const calls = partIds(previous, "tool-call");
  const results = partIds(messages[messages.length - 1], "tool-result");
  if (results.size === 0 || results.size !== calls.size) return false;
  for (const id of results) {
    if (!calls.has(id)) return false;
  }
  return true;
}
