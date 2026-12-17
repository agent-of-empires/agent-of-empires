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
    constants.O_RDWR | constants.O_APPEND,
  );
  try {
    const { size } = await file.stat();
    let prefix = "";
    if (size > 0) {
      const last = Buffer.alloc(1);
      await file.read(last, 0, 1, size - 1);
      if (last[0] !== 0x0a) prefix = "\n";
    }
    await file.writeFile(prefix + lines + "\n");
  } finally {
    await file.close();
  }
}

interface LoadedRecord {
  message: ModelMessage;
  /** A user-only turn that finished without a reply, not a torn append. */
  finalized: boolean;
}

/** Skip malformed records and an incomplete trailing turn; missing IDs fail. */
export async function loadTranscript(
  dir: string,
  sessionId: string,
): Promise<ModelMessage[]> {
  const raw = await readFile(transcriptPath(dir, sessionId), "utf8");

  const records: LoadedRecord[] = [];
  for (const line of raw.split("\n")) {
    const trimmed = line.trim();
    if (!trimmed) continue;
    let parsed: unknown;
    try {
      parsed = JSON.parse(trimmed);
    } catch {
      continue;
    }
    const record = parseRecord(parsed);
    if (record) records.push(record);
  }

  const sanitized = sanitizeRecords(records);
  while (sanitized.length > 0) {
    const last = sanitized[sanitized.length - 1];
    if (last.message.role === "user" && !last.finalized) {
      sanitized.pop();
      continue;
    }
    break;
  }
  return sanitized.map((record) => record.message);
}

function parseRecord(value: unknown): LoadedRecord | null {
  if (typeof value !== "object" || value === null) return null;
  const role = (value as { role?: unknown }).role;
  const content = (value as { content?: unknown }).content;
  if (role === "user" && typeof content === "string") {
    const finalized = (value as { complete?: unknown }).complete === true;
    return { message: { role: "user", content }, finalized };
  }
  if (role === "assistant" && typeof content === "string") {
    return { message: { role: "assistant", content }, finalized: false };
  }
  if (role === "assistant" && Array.isArray(content)) {
    if (!content.length || !content.every(isAssistantPart)) return null;
    return {
      message: {
        role: "assistant",
        content: content as never,
      },
      finalized: false,
    };
  }
  if (role === "tool" && Array.isArray(content)) {
    if (!content.length || !content.every(isToolPart)) return null;
    return {
      message: { role: "tool", content: content as never },
      finalized: false,
    };
  }
  return null;
}

function isAssistantPart(part: unknown): boolean {
  if (typeof part !== "object" || part === null) return false;
  const value = part as Record<string, unknown>;
  if (value.type === "text") return typeof value.text === "string";
  if (value.type === "tool-call") {
    return (
      typeof value.toolCallId === "string" &&
      typeof value.toolName === "string" &&
      "input" in value
    );
  }
  return false;
}

function isToolPart(part: unknown): boolean {
  if (typeof part !== "object" || part === null) return false;
  const value = part as Record<string, unknown>;
  if (
    value.type !== "tool-result" ||
    typeof value.toolCallId !== "string" ||
    typeof value.toolName !== "string"
  ) {
    return false;
  }
  const output = value.output;
  if (typeof output !== "object" || output === null) return false;
  const wrapped = output as Record<string, unknown>;
  return (
    (wrapped.type === "json" || wrapped.type === "error-text") &&
    "value" in wrapped
  );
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

function sanitizeRecords(records: LoadedRecord[]): LoadedRecord[] {
  const sanitized: LoadedRecord[] = [];
  for (let i = 0; i < records.length; i += 1) {
    const record = records[i];
    if (record.message.role === "assistant" && Array.isArray(record.message.content)) {
      const parts = record.message.content as Record<string, unknown>[];
      const next = records[i + 1];
      const resultParts =
        next?.message.role === "tool" && Array.isArray(next.message.content)
          ? (next.message.content as Record<string, unknown>[])
          : [];
      const resultIds = new Set(
        resultParts
          .map((part) => part.toolCallId)
          .filter((id): id is string => typeof id === "string"),
      );
      const keptIds = new Set(
        parts
          .filter((part) => part.type === "tool-call")
          .map((part) => part.toolCallId)
          .filter(
            (id): id is string => typeof id === "string" && resultIds.has(id),
          ),
      );
      const keptParts = parts.filter(
        (part) =>
          part.type === "text" ||
          (part.type === "tool-call" &&
            typeof part.toolCallId === "string" &&
            keptIds.has(part.toolCallId)),
      );
      if (keptParts.length) {
        sanitized.push({
          message: { role: "assistant", content: keptParts as never },
          finalized: false,
        });
      } else if (
        sanitized.at(-1)?.message.role === "user" &&
        !sanitized.at(-1)?.finalized
      ) {
        sanitized.pop();
      }
      if (next?.message.role === "tool") {
        const keptResults = resultParts.filter(
          (part) =>
            typeof part.toolCallId === "string" &&
            keptIds.has(part.toolCallId),
        );
        if (keptResults.length) {
          sanitized.push({
            message: { role: "tool", content: keptResults as never },
            finalized: false,
          });
        }
        i += 1;
      }
      continue;
    }
    if (record.message.role === "tool") continue;
    sanitized.push(record);
  }
  return sanitized;
}
