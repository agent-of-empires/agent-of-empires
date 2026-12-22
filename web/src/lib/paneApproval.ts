// Answers a pane Session's published approval. The Daemon's pane broker writes the
// agent plugin's reply file and sends its declared keys, so this is the only write a
// Client makes for one.

import type { ApprovalDecision } from "./acpTypes";

/** How long an answer may stay unanswered before the card says it was not confirmed. */
const ANSWER_TIMEOUT_MS = 20_000;

/** A refusal from the approval endpoint, keeping the status and `AoE-Error-Code` a card acts on. */
export class PaneApprovalError extends Error {
  readonly status: number | undefined;
  readonly code: string | undefined;

  constructor(message: string, status: number | undefined, code: string | undefined) {
    super(message);
    this.name = "PaneApprovalError";
    this.status = status;
    this.code = code;
  }

  /** Nothing is pending under that nonce any more, so the card can leave. */
  get gone(): boolean {
    // Only the Daemon's code settles the card; a proxy or route 404 must keep it answerable.
    return this.code === "pending_target_gone";
  }

  /** The decision was recorded but the pane was not woken, so only it can be retried. */
  get wakeFailed(): boolean {
    return this.code === "approval_wake_failed";
  }
}

/** A refusal body is either a plain message or the API's `{error, message}` JSON. */
function refusalMessage(body: string, status: number): string {
  const trimmed = body.trim();
  if (trimmed.startsWith("{")) {
    try {
      const payload = JSON.parse(trimmed) as { message?: unknown };
      if (typeof payload.message === "string" && payload.message.trim()) return payload.message;
    } catch {
      // Not JSON after all: the body itself is the message.
    }
  }
  return trimmed || `The answer was refused (${status}).`;
}

/**
 * `POST /api/sessions/{id}/acp/approvals/{nonce}`; throws a `PaneApprovalError` on a refusal.
 * The request is bounded so a stalled answer cannot keep every card disabled.
 */
export async function resolvePaneApproval(
  sessionId: string,
  nonce: string,
  decision: ApprovalDecision,
  timeoutMs = ANSWER_TIMEOUT_MS,
): Promise<void> {
  let res: Response;
  try {
    res = await fetch(`/api/sessions/${encodeURIComponent(sessionId)}/acp/approvals/${encodeURIComponent(nonce)}`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ decision }),
      signal: AbortSignal.timeout(timeoutMs),
    });
  } catch (error) {
    // A timeout arrives as an `AbortSignal.timeout` rejection, whatever its realm.
    const name = error && typeof error === "object" && "name" in error ? String(error.name) : "";
    if (name === "TimeoutError" || name === "AbortError") {
      throw new PaneApprovalError(
        "The answer was not confirmed in time. Check the prompt before you answer again.",
        undefined,
        undefined,
      );
    }
    throw new PaneApprovalError(
      "The answer could not be sent. Check the connection and try again.",
      undefined,
      undefined,
    );
  }
  if (res.ok) return;
  const body = await res.text().catch(() => "");
  throw new PaneApprovalError(
    refusalMessage(body, res.status),
    res.status,
    res.headers.get("AoE-Error-Code") ?? undefined,
  );
}
