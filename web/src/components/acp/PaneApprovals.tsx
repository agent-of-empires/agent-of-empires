// A pane Session's approval. The Daemon's pane broker publishes it on the Session
// row, because a pane has no control stream to fold, and answers it through the
// agent's plugin: the reply file plus the plugin's declared keys. So this card posts
// to the same endpoint a worker approval uses, and the row drops it once the
// plugin's prompt is gone.
//
// No "Always" here: the row says an approval is pending, not whether the agent
// offered to remember this one.

import { useEffect, useId, useRef, useState, type KeyboardEvent, type RefObject } from "react";
import { AlertTriangle, Check, Shield, X } from "lucide-react";
import type { ApprovalDecision } from "../../lib/acpTypes";
import { PaneApprovalError, resolvePaneApproval } from "../../lib/paneApproval";
import type { PendingApprovalSummary } from "../../lib/types";
import { PROMPT_CARD, PROMPT_CARD_HEADER, PROMPT_ERROR, PROMPT_PRIMARY, PROMPT_REFUSE } from "./promptCard";

const ENABLED_BUTTON = 'button:not([disabled]):not([aria-disabled="true"])';

/** A held key's repeats do not press a decision; each answer takes its own key press. */
function ignoreRepeat(e: KeyboardEvent) {
  if (e.repeat) e.preventDefault();
}

interface Props {
  sessionId: string;
  approvals: PendingApprovalSummary[];
  /** A read-only server refuses the write, so the card says so instead of failing. */
  readOnly?: boolean;
  /**
   * This Session's own transcript, where focus lands when the last card leaves. A
   * document-wide lookup can reach a kept-but-hidden view of another Session.
   */
  focusFallback?: RefObject<HTMLElement | null>;
}

export function PaneApprovals({ sessionId, approvals, readOnly, focusFallback }: Props) {
  const [inflight, setInflight] = useState<string | null>(null);
  const [failed, setFailed] = useState<{ nonce: string; message: string } | null>(null);
  // Prompts the Daemon reports gone drop their card locally before a row poll
  // removes them. Nonces include the snapshot revision, so a new prompt gets a new
  // nonce and this list needs no pruning.
  const [answered, setAnswered] = useState<string[]>([]);
  // A wake failure is known before the next row poll carries its retry state, so
  // remember the accepted decision locally as well.
  const [accepted, setAccepted] = useState<Record<string, ApprovalDecision>>({});
  const container = useRef<HTMLDivElement | null>(null);
  const cards = useRef(new Map<string, HTMLDivElement>());
  /** The card that last held focus, so its removal can pick the next one. */
  const focusedCard = useRef<string | null>(null);
  const focusedElement = useRef<HTMLElement | null>(null);
  /** The user moved focus out of the card themselves (blurred to the body). */
  const focusLeftCard = useRef(false);
  const idPrefix = useId();

  // A choice's options are answers, not allow and deny, and the endpoint answers with
  // the plugin's keys alone, so this card draws none of them.
  const pending = approvals.filter((approval) => !approval.choice && !answered.includes(approval.nonce));

  const retryChoice = (approval: PendingApprovalSummary): ApprovalDecision | null => {
    if (approval.retry && approval.accepted_decision) return approval.accepted_decision;
    return accepted[approval.nonce] ?? null;
  };

  // A card leaves under the user twice: their own answer, or a row poll that stops
  // publishing it. Its focused button also goes when the card turns into Retry.
  // Focus only continues from the body; a user who moved on keeps where they went.
  useEffect(() => {
    const tracked = focusedCard.current;
    if (!tracked) return;
    if (focusLeftCard.current) {
      focusedCard.current = null;
      focusedElement.current = null;
      focusLeftCard.current = false;
      return;
    }
    const active = document.activeElement;
    if (active && active !== document.body) return;
    const el = focusedElement.current;
    if (el && el.isConnected) return;
    const card = cards.current.get(tracked);
    if (card) {
      card.querySelector<HTMLElement>(ENABLED_BUTTON)?.focus();
      return;
    }
    focusedCard.current = null;
    focusedElement.current = null;
    // A prompt replaced by a different one must not hand focus to the new prompt's
    // Allow, or a stray Enter would answer it unread. Focus the card itself instead.
    const nextCard = container.current?.querySelector<HTMLElement>('[data-testid="pane-approval"]');
    if (nextCard) {
      nextCard.focus();
      return;
    }
    focusFallback?.current?.focus();
  }, [approvals, answered, accepted, inflight, focusFallback]);

  if (pending.length === 0) return null;

  // `aria-disabled` keeps the chosen control focused while an answer is in flight, so a
  // refusal returns focus to that choice; `answer` ignores further clicks meanwhile.
  const blocked = readOnly || inflight !== null;

  const answer = async (nonce: string, decision: ApprovalDecision) => {
    if (readOnly || inflight) return;
    setInflight(nonce);
    setFailed(null);
    try {
      await resolvePaneApproval(sessionId, nonce, decision);
      // A 204 only confirms broker delivery; the provider can still publish the
      // nonce with the accepted decision, so keep the choice retryable.
      setAccepted((seen) => ({ ...seen, [nonce]: decision }));
    } catch (error) {
      // A prompt the Daemon no longer holds cannot be answered here, so the card goes
      // with it; a wake failure keeps only the accepted choice retryable.
      if (error instanceof PaneApprovalError && error.gone) {
        setAnswered((seen) => [...seen, nonce]);
      } else {
        if (error instanceof PaneApprovalError && error.wakeFailed) {
          setAccepted((seen) => ({ ...seen, [nonce]: decision }));
        }
        setFailed({ nonce, message: error instanceof Error ? error.message : String(error) });
      }
    } finally {
      setInflight(null);
    }
  };

  return (
    <div ref={container} data-testid="pane-approvals" className="mt-3 flex flex-col gap-2">
      {pending.map((approval, index) => {
        const retry = retryChoice(approval);
        const titleId = `${idPrefix}-${index}-title`;
        const targetId = `${idPrefix}-${index}-target`;
        const describedBy = approval.target ? `${titleId} ${targetId}` : titleId;
        return (
          <div
            key={approval.nonce}
            ref={(node) => {
              if (node) cards.current.set(approval.nonce, node);
              else cards.current.delete(approval.nonce);
            }}
            tabIndex={-1}
            role="group"
            aria-labelledby={titleId}
            onFocus={(e) => {
              focusedCard.current = approval.nonce;
              focusedElement.current = e.target;
              focusLeftCard.current = false;
            }}
            onBlur={(e) => {
              // A blur while the control is still in the document means the user moved
              // focus away; a control removed by React does not blur it.
              const next = e.relatedTarget;
              if (e.currentTarget.isConnected && !(next instanceof Node && e.currentTarget.contains(next))) {
                focusLeftCard.current = true;
              }
            }}
            data-testid="pane-approval"
            className={`${PROMPT_CARD} border-surface-600 bg-surface-850 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500`}
          >
            <div className={PROMPT_CARD_HEADER}>
              {approval.destructive ? (
                <AlertTriangle className="h-4 w-4 shrink-0 text-attention" aria-hidden="true" />
              ) : (
                <Shield className="h-4 w-4 shrink-0 text-text-muted" aria-hidden="true" />
              )}
              {/* The plugin's title is the whole prompt, so it wraps rather than truncates. */}
              <span id={titleId} className="min-w-0 break-words font-medium text-text-primary">
                {approval.tool_name || "Approval needed"}
              </span>
              {approval.target ? (
                <span id={targetId} className="min-w-0 break-words text-text-muted">
                  {approval.target}
                </span>
              ) : null}
            </div>
            <div className="flex flex-wrap items-center gap-2 px-3 py-2">
              {retry ? (
                <button
                  type="button"
                  disabled={readOnly}
                  aria-disabled={blocked || undefined}
                  aria-describedby={describedBy}
                  onClick={() => void answer(approval.nonce, retry)}
                  onKeyDown={ignoreRepeat}
                  className={retry === "Deny" ? PROMPT_REFUSE : PROMPT_PRIMARY}
                >
                  {retry === "Deny" ? (
                    <X className="h-4 w-4" aria-hidden="true" />
                  ) : (
                    <Check className="h-4 w-4" aria-hidden="true" />
                  )}{" "}
                  Retry {retry === "AllowAlways" ? "Allow always" : retry}
                </button>
              ) : (
                <>
                  <button
                    type="button"
                    disabled={readOnly}
                    aria-disabled={blocked || undefined}
                    aria-describedby={describedBy}
                    onClick={() => void answer(approval.nonce, "Allow")}
                    onKeyDown={ignoreRepeat}
                    className={PROMPT_PRIMARY}
                  >
                    <Check className="h-4 w-4" aria-hidden="true" /> Allow
                  </button>
                  <button
                    type="button"
                    disabled={readOnly}
                    aria-disabled={blocked || undefined}
                    aria-describedby={describedBy}
                    onClick={() => void answer(approval.nonce, "Deny")}
                    onKeyDown={ignoreRepeat}
                    className={PROMPT_REFUSE}
                  >
                    <X className="h-4 w-4" aria-hidden="true" /> Deny
                  </button>
                </>
              )}
              {readOnly ? <span className="text-meta text-text-muted">The server is read-only.</span> : null}
            </div>
            {/* A mounted live status announces refusals while focus stays on the decision button. */}
            <p
              role="status"
              aria-live="polite"
              data-testid="pane-approval-error"
              className={
                failed?.nonce === approval.nonce
                  ? PROMPT_ERROR
                  : retry
                    ? "px-3 text-xs md:text-meta text-text-muted"
                    : "sr-only"
              }
            >
              {failed?.nonce === approval.nonce
                ? failed.message
                : retry
                  ? "Answer recorded. Retry if the agent does not continue."
                  : ""}
            </p>
          </div>
        );
      })}
    </div>
  );
}
