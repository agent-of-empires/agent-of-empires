import type { McpAccessChoice } from "./types";

export const AOE_MCP_SERVER = "aoe";

const ARG_KEYS = ["session_id", "parent_session_id", "children_of", "session"] as const;
const RESULT_KEYS = ["session_id", "id", "parent_session_id"] as const;
const SESSION_ID = /^[0-9a-f]{8,}$/i;
const MAX_LINKS = 6;

function collect(source: unknown, keys: readonly string[], into: Set<string>) {
  if (!source || typeof source !== "object") return;
  for (const key of keys) {
    const value = (source as Record<string, unknown>)[key];
    if (typeof value === "string" && SESSION_ID.test(value)) into.add(value);
  }
}

function parseObject(text: string | undefined): unknown {
  if (!text) return null;
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

/** Ids of the sessions an aoe tool call names in its arguments or its result. */
export function aoeSessionIds(args: Record<string, unknown> | null, output: string | undefined): string[] {
  const ids = new Set<string>();
  collect(args, ARG_KEYS, ids);
  const parsed = parseObject(output);
  collect(parsed, RESULT_KEYS, ids);
  if (parsed && typeof parsed === "object") collect((parsed as { session?: unknown }).session, RESULT_KEYS, ids);
  const rows = Array.isArray(parsed)
    ? parsed
    : parsed && typeof parsed === "object"
      ? (parsed as { sessions?: unknown }).sessions
      : null;
  if (Array.isArray(rows)) for (const row of rows) collect(row, RESULT_KEYS, ids);
  return [...ids].slice(0, MAX_LINKS);
}

/** Title of the session a link or adopt request names, when the list holds it. */
export function linkPeerTitle(
  sessions: { id: string; title: string }[],
  request: { kind: string; peer?: string; child?: string } | undefined,
): string | undefined {
  return linkPeerRow(sessions, request)?.title;
}

/** The aoe tools reach of the session a link or adopt request names, when the list holds it. */
export function linkPeerAccess(
  sessions: { id: string; mcp_access?: Exclude<McpAccessChoice, "inherit"> }[],
  request: { kind: string; peer?: string; child?: string } | undefined,
): McpAccessChoice | undefined {
  const row = linkPeerRow(sessions, request);
  return row ? (row.mcp_access ?? "inherit") : undefined;
}

function linkPeerRow<T extends { id: string }>(
  sessions: T[],
  request: { kind: string; peer?: string; child?: string } | undefined,
): T | undefined {
  const named = request?.kind === "link" ? request.peer : request?.kind === "adopt" ? request.child : undefined;
  return named ? sessions.find((s) => s.id === named) : undefined;
}
