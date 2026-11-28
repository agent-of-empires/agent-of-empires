// Inline card for a pending ACP URL-mode elicitation. "Open link" opens the URL
// and accepts (consent, not completion); it never opens by itself.

import { useCallback, useEffect, useMemo, useRef, useState, type MouseEvent } from "react";
import { ExternalLink } from "lucide-react";
import type { ElicitationResolution, UrlElicitation } from "../../lib/acpTypes";
import { OFFLINE_TITLE, useServerDown } from "../../lib/connectionState";
import {
  PROMPT_CARD,
  PROMPT_CARD_HEADER,
  PROMPT_ERROR,
  PROMPT_KIND,
  PROMPT_PRIMARY,
  PROMPT_REFUSE,
  PROMPT_SECONDARY,
} from "./promptCard";

interface Props {
  elicitation: UrlElicitation;
  onResolve: (resolution: ElicitationResolution) => Promise<void>;
}

/** Parses `raw` and keeps only http(s); relative and other schemes yield null. */
function parseWebUrl(raw: string): URL | null {
  try {
    const url = new URL(raw);
    return url.protocol === "http:" || url.protocol === "https:" ? url : null;
  } catch {
    return null;
  }
}

export function UrlElicitationCard({ elicitation, onResolve }: Props) {
  const offline = useServerDown();
  const [phase, setPhase] = useState<"pending" | "submitting" | "rolled-back">("pending");
  const url = useMemo(() => parseWebUrl(elicitation.url), [elicitation.url]);
  const cardRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLElement | null>(null);

  // A failed submit re-enables the buttons; put focus back unless the user moved it elsewhere.
  useEffect(() => {
    if (phase !== "rolled-back") return;
    const active = document.activeElement;
    if (active === document.body || cardRef.current?.contains(active)) triggerRef.current?.focus();
  }, [phase]);

  const run = useCallback(
    async (resolution: ElicitationResolution, trigger: HTMLElement) => {
      triggerRef.current = trigger;
      setPhase("submitting");
      try {
        await onResolve(resolution);
      } catch {
        setPhase("rolled-back");
      }
    },
    [onResolve],
  );

  const open = useCallback(
    (e: MouseEvent<HTMLButtonElement>) => {
      if (!url) return;
      // Synchronous from the click so popup blockers allow it.
      window.open(url.href, "_blank", "noopener,noreferrer");
      void run({ action: "accept", answers: {} }, e.currentTarget);
    },
    [url, run],
  );

  const disabled = offline || phase === "submitting";

  return (
    <div
      ref={cardRef}
      className={`${PROMPT_CARD} border-surface-700/50 bg-surface-850`}
      role="alertdialog"
      aria-label="Link requested by the agent"
    >
      <div className={PROMPT_CARD_HEADER}>
        <ExternalLink className="h-3.5 w-3.5 shrink-0 text-brand-500" />
        <span className={PROMPT_KIND}>Open link</span>
        {elicitation.title && (
          <span className="min-w-0 flex-1 truncate text-xs text-text-secondary">{elicitation.title}</span>
        )}
      </div>

      <div className="flex flex-col gap-3 px-3 py-3">
        <p className="whitespace-pre-wrap break-words text-[13px] text-text-primary">{elicitation.message}</p>
        {elicitation.description && (
          <p className="whitespace-pre-wrap break-words text-[12px] text-text-dim">{elicitation.description}</p>
        )}
        {url && <p className="break-all text-sm font-medium text-text-primary">{url.host}</p>}
        <p className="select-text break-all font-mono text-[12px] text-text-secondary">{elicitation.url}</p>
        {url?.protocol === "http:" && (
          <p className="text-xs text-status-error-text">This link is not encrypted (http).</p>
        )}
        {!url && <p className="text-xs text-status-error-text">This link is not a valid http or https URL.</p>}
      </div>

      {phase === "rolled-back" && <p className={`${PROMPT_ERROR} pb-1`}>Could not reach the server. Try again.</p>}
      {offline && <p className={`${PROMPT_ERROR} pb-1`}>{OFFLINE_TITLE}</p>}

      <div className="flex items-stretch gap-1.5 border-t border-surface-700/40 p-2">
        <button
          type="button"
          className={`${PROMPT_PRIMARY} flex-1 ${phase === "submitting" ? "opacity-70 cursor-wait" : disabled || !url ? "opacity-60" : ""}`}
          disabled={disabled || !url}
          onClick={open}
        >
          {phase === "submitting" ? "Submitting…" : "Open link"}
        </button>
        <button
          type="button"
          className={`${PROMPT_SECONDARY} disabled:opacity-60`}
          disabled={disabled}
          onClick={(e) => void run({ action: "decline" }, e.currentTarget)}
          title="Do not open the link; the agent continues without it"
        >
          Decline
        </button>
        <button
          type="button"
          className={`${PROMPT_REFUSE} disabled:opacity-60`}
          disabled={disabled}
          onClick={(e) => void run({ action: "cancel" }, e.currentTarget)}
          title="Cancel the agent's tool call"
        >
          Cancel
        </button>
      </div>
    </div>
  );
}
