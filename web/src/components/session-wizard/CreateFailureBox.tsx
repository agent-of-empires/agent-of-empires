import { useEffect, useRef, useState } from "react";
import { writeClipboard } from "../../lib/clipboard";
import type { CreateFailure } from "../../lib/types";
import { BUTTON_INLINE, BUTTON_PRIMARY, BUTTON_SECONDARY } from "../../lib/surfaces";
import { FAILURE_ACTION_LABEL, type FailureAction, type FailureView } from "./createFailureView";

const OUTPUT_LINES = 8;

/** A failed create: what failed, where, one way forward, and the reference to look it up by.
 *  A question view renders calm, without the reference. Keyed by its reference, so "Copied"
 *  never outlives the failure it copied. */
export function CreateFailureBox({
  failure,
  view,
  output,
  onAction,
  busy = false,
  blocked,
}: {
  failure: CreateFailure;
  view: FailureView;
  /** The last create-progress output, shown only where the view asks for it. */
  output: string[];
  onAction: (action: FailureAction) => void;
  busy?: boolean;
  /** Actions the form can't run yet, such as a resend before Launch could send. */
  blocked?: (action: FailureAction) => boolean;
}) {
  const boxRef = useRef<HTMLDivElement | null>(null);
  const [copied, setCopied] = useState(false);
  useEffect(() => {
    boxRef.current?.focus();
  }, [failure]);

  const reference = view.question ? null : failure.reference;
  const tail = view.showOutput ? output.slice(-OUTPUT_LINES) : [];
  const button = (action: FailureAction, primary: boolean) => (
    <button
      type="button"
      disabled={busy || !!blocked?.(action)}
      onClick={() => onAction(action)}
      data-testid={`create-failure-${action}`}
      className={primary ? BUTTON_PRIMARY : BUTTON_SECONDARY}
    >
      {FAILURE_ACTION_LABEL[action]}
    </button>
  );

  return (
    <div
      ref={boxRef}
      role={view.question ? "group" : "alert"}
      aria-label={view.question ? view.title : undefined}
      tabIndex={-1}
      data-testid="create-failure"
      className={`mb-3 rounded-xl border p-3 text-[15px] md:text-sm outline-none focus-visible:ring-2 ${
        view.question
          ? "border-surface-700/60 bg-surface-800 focus-visible:ring-brand-600/60"
          : "border-status-error/40 bg-status-error/10 focus-visible:ring-status-error/60"
      }`}
    >
      <p className={`font-semibold ${view.question ? "text-text-primary" : "text-status-error"}`}>{view.title}</p>
      {view.step && <p className="mt-1 text-text-secondary">{view.step}</p>}
      {view.detail && <p className="mt-1 break-words text-text-primary">{view.detail}</p>}
      {tail.length > 0 && (
        <pre
          data-testid="create-failure-output"
          className="mt-2 max-h-24 overflow-auto whitespace-pre-wrap break-all rounded bg-surface-900 p-2 font-mono text-xs md:text-meta text-text-secondary"
        >
          {tail.join("\n")}
        </pre>
      )}
      <div className="mt-3 flex flex-wrap gap-2">
        {button(view.primary, true)}
        {view.secondary && button(view.secondary, false)}
      </div>
      {reference && (
        <p className="mt-2 flex flex-wrap items-center gap-x-2 text-meta text-text-secondary">
          <span data-testid="create-failure-reference">
            Reference <span className="font-mono">{reference.slice(0, 8)}…</span> · in debug.log
          </span>
          <button
            type="button"
            onClick={() => void writeClipboard(reference).then(setCopied)}
            className={BUTTON_INLINE}
          >
            {copied ? "Copied" : "Copy"}
          </button>
        </p>
      )}
    </div>
  );
}
