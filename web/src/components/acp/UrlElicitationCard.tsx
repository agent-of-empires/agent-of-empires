// Opening a link is consent, not proof that sign-in finished.

import { useCallback, useId, useMemo, useRef, useState, type FormEvent, type MouseEvent } from "react";
import { flushSync } from "react-dom";
import { ExternalLink } from "lucide-react";
import { ElicitationBusyError, type ElicitationResolution, type UrlElicitation } from "../../lib/acpTypes";
import { OFFLINE_TITLE, useServerDown } from "../../lib/connectionState";
import { openWebTab } from "../../lib/openInNewTab";
import { INPUT } from "../../lib/surfaces";
import { isNativeApp } from "../../lib/platform";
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

function isLoopback(host: string): boolean {
  return host === "localhost" || host === "[::1]" || /^127(?:\.\d+){3}$/.test(host);
}

function hasLoopbackCallback(url: URL | null): boolean {
  const redirects = url?.searchParams.getAll("redirect_uri") ?? [];
  const states = url?.searchParams.getAll("state") ?? [];
  const redirect = redirects.length === 1 ? parseWebUrl(redirects[0]!) : null;
  return (
    !!redirect && redirect.protocol === "http:" && isLoopback(redirect.hostname) && states.length === 1 && !!states[0]
  );
}

export function UrlElicitationCard({ elicitation, stale, onResolve }: Props) {
  const offline = useServerDown();
  const [phase, setPhase] = useRequestState<RequestPhase>(elicitation.nonce, "phase", () => "pending");
  const url = useMemo(() => parseWebUrl(elicitation.url), [elicitation.url]);
  const cardRef = useRef<HTMLDivElement>(null);
  const callbackRef = useRef<HTMLInputElement>(null);
  const callbackId = useId();
  const instructionId = useId();
  const [callbackUrl, setCallbackUrl] = useRequestState(elicitation.nonce, "callback-url", () => "");
  const [error, setError] = useRequestState<string | null>(elicitation.nonce, "callback-error", () => null);
  const [opened, setOpened] = useRequestState(elicitation.nonce, "opened", () => false);
  const [blocked, setBlocked] = useState(false);
  const [invalid, setInvalid] = useState(false);
  const nativeSameOrigin = !!url && isNativeApp() && url.origin === window.location.origin;
  const manualConfirmation = nativeSameOrigin || blocked;
  const hostname = window.location.hostname;
  const localName = /(^|\.)localhost\.*$/i.test(hostname);
  const remote = !localName && !["127.0.0.1", "[::1]", "::1"].includes(hostname);
  const pasteBack = remote && !isLoopback(hostname) && hasLoopbackCallback(url);

  const run = useCallback(
    async (resolution: ElicitationResolution, trigger: HTMLElement) => {
      setError(null);
      setPhase("submitting");
      try {
        await onResolve(resolution);
      } catch (e) {
        flushSync(() => {
          setPhase("rolled-back");
          setError(
            e instanceof Error && (resolution.action === "open_callback" || e instanceof ElicitationBusyError)
              ? e.message
              : "Could not reach the server. Try again.",
          );
        });
        // The buttons are enabled again; give focus back unless the user moved it elsewhere.
        const active = document.activeElement;
        if (active === document.body || cardRef.current?.contains(active)) trigger.focus();
      }
    },
    [onResolve, setPhase, setError],
  );

  const open = useCallback(
    (e: MouseEvent<HTMLButtonElement>) => {
      if (!url || stale) return;
      // Synchronous from the click so popup blockers allow it. Only the first click launches;
      // a retry after a failed POST must not open another tab.
      if (!opened) {
        if (!openWebTab(url.href)) {
          setBlocked(true);
          return;
        }
        setOpened(true);
      }
      if (!pasteBack) void run({ action: "open" }, e.currentTarget);
    },
    [url, stale, run, opened, setOpened, pasteBack],
  );

  const confirmOpened = useCallback(
    (e: MouseEvent<HTMLButtonElement>) => {
      setOpened(true);
      void run({ action: "open" }, e.currentTarget);
    },
    [run, setOpened],
  );

  const disabled = offline || phase === "submitting";
  const submitCallback = (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    if (disabled || stale || !callbackRef.current) return;
    void run({ action: "open_callback", callback_url: callbackUrl.trim() }, callbackRef.current);
  };

  return (
    <div
      ref={cardRef}
      className={`${PROMPT_CARD} shrink-0 border-surface-700/50 bg-surface-850`}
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
        {manualConfirmation && url && !stale ? (
          <a
            href={url.href}
            target="_blank"
            rel="noopener noreferrer"
            aria-describedby={instructionId}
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
          <p className="text-xs md:text-meta text-status-warning-text">This link is not encrypted (http).</p>
        )}
        {remote && !pasteBack && (
          <p className="text-xs md:text-meta text-status-warning-text">
            This opens in your browser here. If the agent runs on another machine, sign-in that returns to localhost may
            not complete.
          </p>
        )}
        {!url && (
          <p className="text-xs md:text-meta text-status-error-text">This link is not a valid http or https URL.</p>
        )}
      </div>

      {pasteBack && (
        <form onSubmit={submitCallback} className="flex flex-col gap-2 px-3 pb-3" aria-label="Return sign-in address">
          <p id={`${callbackId}-help`} className="text-meta text-text-secondary">
            Sign in in the new tab. If it ends on a localhost address that does not load, paste that full address here.
            AoE sends it to the agent's machine. Continue without pasting only if you do not need this step.
          </p>
          <label htmlFor={callbackId} className="text-meta text-text-primary">
            Address the browser ended up on
          </label>
          <input
            ref={callbackRef}
            id={callbackId}
            name="callback_url"
            type="url"
            required
            aria-invalid={invalid}
            onInvalid={() => setInvalid(true)}
            aria-describedby={`${callbackId}-help${error ? ` ${callbackId}-error` : ""}`}
            className={INPUT}
            autoComplete="off"
            autoCorrect="off"
            autoCapitalize="none"
            spellCheck={false}
            value={callbackUrl}
            onChange={(e) => {
              setCallbackUrl(e.target.value);
              setError(null);
              setInvalid(false);
            }}
            disabled={disabled || stale}
          />
          <button type="submit" className={`${PROMPT_PRIMARY} self-start`} disabled={disabled || stale}>
            {phase === "submitting" ? "Submitting…" : "Send address"}
          </button>
        </form>
      )}
      <p id={`${callbackId}-error`} role="status" className={`${PROMPT_ERROR} ${error ? "pb-1" : ""}`}>
        {error}
      </p>
      {stale && (
        <p className="px-3 pb-1 text-meta text-text-secondary">
          Waiting for the session state before the link can open.
        </p>
      )}
      {manualConfirmation && !stale && (
        <p id={instructionId} className="px-3 pb-1 text-meta text-text-secondary">
          {nativeSameOrigin
            ? "This link opens over the dashboard in the phone app. Open it, then return here to confirm."
            : "Your browser blocked the popup. Open the link above, then confirm."}
        </p>
      )}
      {offline && <p className={`${PROMPT_ERROR} pb-1`}>{OFFLINE_TITLE}</p>}

      <div className="flex items-stretch gap-1.5 border-t border-surface-700/40 p-2">
        <button
          type="button"
          className={`${PROMPT_PRIMARY} flex-1 ${phase === "submitting" ? "opacity-70 cursor-wait" : disabled || !url || stale ? "opacity-60" : ""}`}
          disabled={disabled || !url || stale}
          onClick={manualConfirmation || (pasteBack && opened) ? confirmOpened : open}
        >
          {phase === "submitting"
            ? "Submitting…"
            : pasteBack && (opened || manualConfirmation)
              ? "Continue without pasting"
              : manualConfirmation
                ? "I opened the link"
                : "Open link"}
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
