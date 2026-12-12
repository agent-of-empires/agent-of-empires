// A pane Session's approval. The Daemon's pane broker publishes it on the Session
// row, because a pane has no control stream to fold, and answers it through the
// agent's plugin: the reply file plus the plugin's declared keys. So this card posts
// to the same endpoint a worker approval uses, and the row drops it once the
// plugin's prompt is gone.
//
// No "Always" here: the row says an approval is pending, not whether the agent
// offered to remember this one.

import { useEffect, useRef, useState } from "react";
import { AlertTriangle, Check, Shield, X } from "lucide-react";
import type { ApprovalDecision } from "../../lib/acpTypes";
import { PaneApprovalError, resolvePaneApproval } from "../../lib/paneApproval";
import type { PendingApprovalSummary } from "../../lib/types";
import { PROMPT_CARD, PROMPT_CARD_HEADER, PROMPT_ERROR, PROMPT_PRIMARY, PROMPT_REFUSE } from "./promptCard";

interface Props {
  sessionId: string;
  approvals: PendingApprovalSummary[];
  /** A read-only server refuses the write, so the card says so instead of failing. */
  readOnly?: boolean;
  /** Called once the answer landed, so the card goes before the next row poll. */
  onResolved?: (nonce: string) => void;
}

export function PaneApprovals({ sessionId, approvals, readOnly, onResolved }: Props) {
  const [inflight, setInflight] = useState<string | null>(null);
  const [failed, setFailed] = useState<{ nonce: string; message: string } | null>(null);
  // The row keeps publishing until the plugin clears its prompt, so an answer hides
  // its own card here rather than leaving it open for a second answer.
  const [answered, setAnswered] = useState<string[]>([]);
  const container = useRef<HTMLDivElement | null>(null);
  const cards = useRef(new Map<string, HTMLDivElement>());
  /** The card that last held focus, so its removal can pick the next one. */
  const focused = useRef<string | null>(null);
  /** Set when this card's own answer removed the card the user was in. */
  const answeredInPlace = useRef(false);

  const pending = approvals.filter((approval) => !answered.includes(approval.nonce));

  // A card can leave under the user twice: their own answer, or a row poll that stops
  // publishing it. Continue from a surviving control, or the transcript fallback the
  // surface marks, and only when focus was in the card rather than moved elsewhere.
  useEffect(() => {
    const tracked = focused.current;
    if (!tracked || cards.current.has(tracked)) return;
    focused.current = null;
    const active = document.activeElement;
    const onBody = !active || active === document.body;
    if (!answeredInPlace.current && !onBody) return;
    answeredInPlace.current = false;
    const next = container.current?.querySelector<HTMLElement>("button:not([disabled])");
    const fallback = document.querySelector<HTMLElement>("[data-focus-fallback]");
    (next ?? fallback)?.focus();
  }, [approvals, answered]);

  if (pending.length === 0) return null;

  const answer = async (nonce: string, decision: ApprovalDecision) => {
    if (readOnly || inflight) return;
    setInflight(nonce);
    setFailed(null);
    if (cards.current.get(nonce)?.contains(document.activeElement)) answeredInPlace.current = true;
    try {
      await resolvePaneApproval(sessionId, nonce, decision);
      setAnswered((seen) => [...seen, nonce]);
      onResolved?.(nonce);
    } catch (error) {
      // A prompt the Daemon no longer holds cannot be answered here, so the card goes
      // with it; anything else stays answerable.
      if (error instanceof PaneApprovalError && error.gone) {
        setAnswered((seen) => [...seen, nonce]);
        onResolved?.(nonce);
      } else {
        setFailed({ nonce, message: error instanceof Error ? error.message : String(error) });
      }
    } finally {
      setInflight(null);
    }
  };

  return (
    <div ref={container} data-testid="pane-approvals" className="mt-3 flex flex-col gap-2">
      {pending.map((approval) => (
        <div
          key={approval.nonce}
          ref={(node) => {
            if (node) cards.current.set(approval.nonce, node);
            else cards.current.delete(approval.nonce);
          }}
          onFocus={() => {
            focused.current = approval.nonce;
          }}
          data-testid="pane-approval"
          className={PROMPT_CARD}
        >
          <div className={PROMPT_CARD_HEADER}>
            {approval.destructive ? (
              <AlertTriangle className="h-4 w-4 shrink-0 text-attention" aria-hidden="true" />
            ) : (
              <Shield className="h-4 w-4 shrink-0 text-text-muted" aria-hidden="true" />
            )}
            {/* The plugin's title is the whole prompt, so it wraps rather than truncates. */}
            <span className="min-w-0 break-words font-medium text-text-primary">
              {approval.tool_name || "Approval needed"}
            </span>
            {approval.target ? <span className="min-w-0 break-words text-text-muted">{approval.target}</span> : null}
          </div>
          <div className="flex flex-wrap items-center gap-2 px-3 py-2">
            <button
              type="button"
              disabled={readOnly || inflight !== null}
              onClick={() => void answer(approval.nonce, "Allow")}
              className={PROMPT_PRIMARY}
            >
              <Check className="h-4 w-4" aria-hidden="true" /> Allow
            </button>
            <button
              type="button"
              disabled={readOnly || inflight !== null}
              onClick={() => void answer(approval.nonce, "Deny")}
              className={PROMPT_REFUSE}
            >
              <X className="h-4 w-4" aria-hidden="true" /> Deny
            </button>
            {readOnly ? <span className="text-meta text-text-muted">The server is read-only.</span> : null}
          </div>
          {failed?.nonce === approval.nonce ? (
            <p data-testid="pane-approval-error" className={PROMPT_ERROR}>
              {failed.message}
            </p>
          ) : null}
        </div>
      ))}
    </div>
  );
}
