// Inline card for a pending ACP URL-mode elicitation. "Open link" opens the URL and sends
// an explicit `open` (consent, not completion); it never opens by itself.

import { useCallback, useMemo, useRef, useState, type MouseEvent } from "react";
import { flushSync } from "react-dom";
import { ExternalLink } from "lucide-react";
import type { ElicitationResolution, UrlElicitation } from "../../lib/acpTypes";
import { OFFLINE_TITLE, useServerDown } from "../../lib/connectionState";
import { useRequestState, type RequestPhase } from "./requestState";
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
  /** Pending state may come from the browser cache; Open waits for the first live snapshot. */
  stale: boolean;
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

const LOOPBACK_HOSTS = ["localhost", "127.0.0.1", "[::1]", "::1"];

export function UrlElicitationCard({ elicitation, stale, onResolve }: Props) {
  const offline = useServerDown();
  const [phase, setPhase] = useRequestState<RequestPhase>(elicitation.nonce, "phase", () => "pending");
  const url = useMemo(() => parseWebUrl(elicitation.url), [elicitation.url]);
  const cardRef = useRef<HTMLDivElement>(null);
  const [opened, setOpened] = useRequestState(elicitation.nonce, "opened", () => false);
  const [blocked, setBlocked] = useState(false);
  const remote = !LOOPBACK_HOSTS.includes(window.location.hostname);

  const run = useCallback(
    async (resolution: ElicitationResolution, trigger: HTMLElement) => {
      setPhase("submitting");
      try {
        await onResolve(resolution);
      } catch {
        flushSync(() => setPhase("rolled-back"));
        // The buttons are enabled again; give focus back unless the user moved it elsewhere.
        const active = document.activeElement;
        if (active === document.body || cardRef.current?.contains(active)) trigger.focus();
      }
    },
    [onResolve, setPhase],
  );

  const open = useCallback(
    (e: MouseEvent<HTMLButtonElement>) => {
      if (!url || stale) return;
      // Synchronous from the click so popup blockers allow it. Only the first click launches;
      // a retry after a failed POST must not open another tab.
      if (!opened) {
        // No feature string: `noopener` makes window.open return null even on success.
        const w = window.open(url.href, "_blank");
        if (!w) {
          setBlocked(true);
          return;
        }
        w.opener = null;
        setOpened(true);
      }
      void run({ action: "open" }, e.currentTarget);
    },
    [url, stale, run, opened, setOpened],
  );

  const confirmOpened = useCallback(
    (e: MouseEvent<HTMLButtonElement>) => {
      setOpened(true);
      void run({ action: "open" }, e.currentTarget);
    },
    [run, setOpened],
  );

  const disabled = offline || phase === "submitting";

  return (
    <div
      ref={cardRef}
      className={`${PROMPT_CARD} border-surface-700/50 bg-surface-850`}
      role="alertdialog"
      data-nonce={elicitation.nonce}
      aria-label="Link requested by the agent"
    >
      <div className={PROMPT_CARD_HEADER}>
        <ExternalLink className="h-3.5 w-3.5 shrink-0 text-brand-500" />
        <span className={PROMPT_KIND}>Open link</span>
      </div>

      <div className="flex flex-col gap-3 px-3 py-3">
        <p className="whitespace-pre-wrap break-words text-[13px] md:text-body text-text-primary">
          {elicitation.message}
        </p>
        {url && <p className="break-all text-sm font-medium text-text-primary">{url.host}</p>}
        {blocked && url && !stale ? (
          <a
            href={url.href}
            target="_blank"
            rel="noopener noreferrer"
            className="select-text break-all font-mono text-[12px] md:text-meta text-text-secondary underline"
          >
            {url.href}
          </a>
        ) : (
          <p className="select-text break-all font-mono text-[12px] md:text-meta text-text-secondary">
            {url ? url.href : elicitation.url}
          </p>
        )}
        {url?.protocol === "http:" && (
          <p className="text-xs md:text-meta text-status-warning">This link is not encrypted (http).</p>
        )}
        {remote && (
          <p className="text-xs md:text-meta text-status-warning">
            This opens in your browser here. If the agent runs on another machine, sign-in that returns to localhost may
            not complete.
          </p>
        )}
        {!url && (
          <p className="text-xs md:text-meta text-status-error-text">This link is not a valid http or https URL.</p>
        )}
      </div>

      {phase === "rolled-back" && <p className={`${PROMPT_ERROR} pb-1`}>Could not reach the server. Try again.</p>}
      {stale && (
        <p className="px-3 pb-1 text-meta text-text-secondary">
          Waiting for the session state before the link can open.
        </p>
      )}
      {blocked && !stale && (
        <p className="px-3 pb-1 text-meta text-text-secondary">
          Your browser blocked the popup. Open the link above, then confirm.
        </p>
      )}
      {offline && <p className={`${PROMPT_ERROR} pb-1`}>{OFFLINE_TITLE}</p>}

      <div className="flex items-stretch gap-1.5 border-t border-surface-700/40 p-2">
        <button
          type="button"
          className={`${PROMPT_PRIMARY} flex-1 ${phase === "submitting" ? "opacity-70 cursor-wait" : disabled || !url || stale ? "opacity-60" : ""}`}
          disabled={disabled || !url || stale}
          onClick={blocked ? confirmOpened : open}
        >
          {phase === "submitting" ? "Submitting…" : blocked ? "I opened the link" : "Open link"}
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
