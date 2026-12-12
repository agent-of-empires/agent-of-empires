// Answers a pane Session's published approval. The Daemon's pane broker writes the
// agent plugin's reply file and sends its declared keys, so this is the only write a
// Client makes for one.

import type { ApprovalDecision } from "./acpTypes";

/** `POST /api/sessions/{id}/acp/approvals/{nonce}`; throws on a refusal so a card can retry. */
export async function resolvePaneApproval(sessionId: string, nonce: string, decision: ApprovalDecision): Promise<void> {
  const res = await fetch(`/api/sessions/${encodeURIComponent(sessionId)}/acp/approvals/${encodeURIComponent(nonce)}`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ decision }),
  });
  if (res.ok) return;
  const detail = await res.text().catch(() => "");
  throw new Error(detail.trim() || `The answer was refused (${res.status}).`);
}
