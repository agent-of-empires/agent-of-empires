import type { SessionResponse, SessionStatus } from "./types";
import { STATUS_TEXT_CLASS } from "./session";
import { meaningText } from "./sidebarMarks";

/** One meaning of a status glyph, shared by Help and the glyph's tooltip. */
export interface StatusMeaning {
  label: string;
  description: string;
}

/** What each status means, in glossary terms. Deleting reads as Error, which it shows as. */
const STATUS_MEANING: Record<SessionStatus, StatusMeaning> = {
  Running: { label: "Running", description: "the Agent is working" },
  Waiting: { label: "Waiting", description: "the Agent needs your input" },
  Starting: { label: "Starting", description: "the Session is starting up" },
  Creating: { label: "Creating", description: "the Session is being created" },
  Idle: { label: "Idle", description: "the Agent is ready for your next message" },
  Stopped: { label: "Stopped", description: "the Session isn't running" },
  Unknown: { label: "Unknown", description: "AoE can't tell this Session's state yet" },
  Error: { label: "Error", description: "the Session failed; also shown while deleting" },
  Deleting: { label: "Error", description: "the Session failed; also shown while deleting" },
};
const FRESH_IDLE_MEANING: StatusMeaning = { label: "Idle, just finished", description: "the Agent finished recently" };
const DORMANT_MEANING: StatusMeaning = {
  label: "Dormant",
  description: "paused to save resources; wakes when you send",
};

/** What a Session's glyph means right now, for its tooltip. */
export function statusMeaning(status: SessionStatus, { fresh = false, dormant = false } = {}): StatusMeaning {
  if (dormant) return DORMANT_MEANING;
  if (fresh && status === "Idle") return FRESH_IDLE_MEANING;
  return STATUS_MEANING[status];
}

/** A Session's state in a word, for a list row's end. `at` is since when, where that is known. */
export function sessionStateText(session: SessionResponse): { text: string; className?: string; at?: string | null } {
  if (session.trashed_at) return { text: "In Trash", at: session.trashed_at };
  if (session.archived_at) return { text: "Archived", at: session.archived_at };
  if (session.snoozed_until) return { text: "Snoozed" };
  const { status, dormant } = session;
  if (dormant) return { text: DORMANT_MEANING.label };
  if (status === "Waiting") return { text: "Waiting", className: "text-status-waiting-text" };
  if (status === "Error") return { text: "Error", className: "text-status-error-text" };
  if (status === "Deleting") return { text: "Deleting…" };
  return { text: STATUS_MEANING[status]?.label ?? status, at: status === "Idle" ? session.idle_entered_at : null };
}

/** The first non-blank line of AoE's recorded error, or null when there is none. */
export function errorSummary(lastError: string | null | undefined): string | null {
  return (
    lastError
      ?.split(/\r?\n/)
      .map((line) => line.trim())
      .find(Boolean) ?? null
  );
}

/**
 * A row glyph's tooltip. A Terminal view Error row shows what AoE recorded instead of guessing a
 * cause (#5055); a Structured view Error row keeps its generic meaning.
 */
export function glyphTooltip(
  status: SessionStatus,
  {
    fresh = false,
    dormant = false,
    lastError = null,
    structured = false,
  }: { fresh?: boolean; dormant?: boolean; lastError?: string | null; structured?: boolean } = {},
): { text: string; detail: string | null } {
  if (status === "Deleting") return { text: "Deleting…", detail: null };
  if (status === "Error" && !structured) {
    const summary = errorSummary(lastError);
    return summary ? { text: "Error", detail: summary } : { text: "Error · no details recorded", detail: null };
  }
  return { text: meaningText(statusMeaning(status, { fresh, dormant })), detail: null };
}

/** One status row in Help: the statuses it stands for, how to draw its glyph, and what it means. */
export interface StatusLegendRow extends StatusMeaning {
  statuses: SessionStatus[];
  variant: "status" | "fresh" | "dormant";
  colorClass: string;
}

/**
 * Help's status rows, generated from the tables above in the order Help shows them.
 * Every status lands in exactly one row; Deleting shares Error's.
 */
export function statusLegend(): StatusLegendRow[] {
  const row = (status: SessionStatus, extra: SessionStatus[] = []): StatusLegendRow => ({
    ...STATUS_MEANING[status],
    statuses: [status, ...extra],
    variant: "status",
    colorClass: STATUS_TEXT_CLASS[status],
  });
  return [
    row("Running"),
    row("Waiting"),
    row("Starting"),
    row("Creating"),
    { ...FRESH_IDLE_MEANING, statuses: [], variant: "fresh", colorClass: "text-status-fresh-idle" },
    row("Idle"),
    { ...DORMANT_MEANING, statuses: [], variant: "dormant", colorClass: "text-status-dormant" },
    row("Stopped"),
    row("Unknown"),
    row("Error", ["Deleting"]),
  ];
}
