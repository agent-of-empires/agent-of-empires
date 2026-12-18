import { useLayoutEffect, useRef, useState, type KeyboardEvent } from "react";
import { Puzzle } from "lucide-react";

import { answerPluginPrompt, type SessionMutation } from "../../lib/api";
import type { PluginPrompt } from "../../lib/types";
import { useServerDown, OFFLINE_TITLE } from "../../lib/connectionState";
import {
  PROMPT_CARD,
  PROMPT_CARD_HEADER,
  PROMPT_ERROR,
  PROMPT_KIND,
  PROMPT_PRIMARY,
  PROMPT_REFUSE,
} from "./promptCard";
import { SessionLink } from "../SessionLink";

interface Props {
  sessionId: string;
  prompt: PluginPrompt;
  /** Title of a Session the prompt names; the id stands in when it is not listed. */
  sessionTitle?: (id: string) => string | undefined;
  /** Receives the Session the daemon returned with the answer, so the store drops the prompt. */
  onSessionMutation?: (mutation: SessionMutation) => void;
}

function until(expiresAt: string): string | null {
  const at = new Date(expiresAt);
  return Number.isNaN(at.getTime()) ? null : at.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}

/** Before a card answered from the keyboard goes away: the next open prompt itself, never one of
 *  its buttons, so a repeated or held Enter cannot answer a prompt nobody has read; else the
 *  composer or, while it is folded away, its expand handle; unless the user moved focus on. */
function handFocusOn(card: HTMLElement | null) {
  const active = document.activeElement;
  if (!card?.isConnected || (active && active !== document.body && !card.contains(active))) return;
  const root = card.closest('[data-testid="structured-view-root"]');
  const prompts = Array.from(root?.querySelectorAll<HTMLElement>('[role="alertdialog"]') ?? []);
  const next = prompts.slice(prompts.indexOf(card) + 1)[0];
  if (next && !next.hasAttribute("tabindex")) next.setAttribute("tabindex", "-1");
  const composer = root?.querySelector<HTMLTextAreaElement>("textarea");
  const usable = composer && !composer.closest("[inert]") ? composer : null;
  (next ?? usable ?? root?.querySelector<HTMLButtonElement>('[data-testid="composer-collapse-toggle"]'))?.focus();
}

/** A held key's repeats do not press Allow or Deny; each answer takes its own key press. */
function ignoreRepeat(e: KeyboardEvent) {
  if (e.repeat) e.preventDefault();
}

const MESSAGES = {
  gone: "This request is no longer open: it was answered elsewhere, timed out or withdrawn.",
  elevation: "Enter your passphrase in the prompt that opened, then allow again.",
  unconfirmed:
    "No reply from AoE, so the answer may or may not have reached the plugin. The card goes away once it did.",
} as const;

/** What a plugin tool asked this Session's user to allow. Everything inside "From the plugin" is
 *  plugin text, rendered as plain text; the rest, including the button labels, is fixed. */
export function PluginPromptCard({ sessionId, prompt, sessionTitle, onSessionMutation }: Props) {
  const offline = useServerDown();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [gone, setGone] = useState(false);
  const [answered, setAnswered] = useState(false);
  const cardRef = useRef<HTMLDivElement>(null);
  // Set while a keyboard answer is in flight, so focus moves on however the card goes away:
  // by this answer's receipt or by a session refresh that drops the prompt first.
  const keyboardAnswer = useRef(false);
  // After a failed keyboard answer: the button to return to once it is enabled again, or the card,
  // unless focus has left the card.
  const refocus = useRef<"plugin-prompt-allow" | "plugin-prompt-deny" | "card" | null>(null);

  useLayoutEffect(() => {
    const card = cardRef.current;
    return () => {
      if (keyboardAnswer.current) handFocusOn(card);
    };
  }, []);

  useLayoutEffect(() => {
    const target = refocus.current;
    const card = cardRef.current;
    if (!target || !card) return;
    const active = document.activeElement;
    if (active && active !== document.body && active !== card) {
      refocus.current = null;
      return;
    }
    const to = target === "card" ? card : card.querySelector<HTMLButtonElement>(`[data-testid="${target}"]`);
    if (!to || (to instanceof HTMLButtonElement && to.disabled)) return;
    refocus.current = null;
    to.focus();
  });

  const answer = async (accept: boolean, keyboard: boolean) => {
    keyboardAnswer.current = keyboard;
    // The disabled button would drop focus to the body, where the composer reclaims it.
    if (keyboard) cardRef.current?.focus();
    setBusy(true);
    setError(null);
    const result = await answerPluginPrompt(sessionId, prompt.id, accept);
    setBusy(false);
    if (result.outcome === "answered") {
      if (keyboardAnswer.current) handFocusOn(cardRef.current);
      keyboardAnswer.current = false;
      setAnswered(true);
      if (result.mutation) onSessionMutation?.(result.mutation);
      return;
    }
    if (keyboardAnswer.current) {
      refocus.current = result.outcome === "gone" ? "card" : accept ? "plugin-prompt-allow" : "plugin-prompt-deny";
    }
    keyboardAnswer.current = false;
    if (result.outcome === "gone") setGone(true);
    setError(
      result.outcome === "refused" ? (accept ? "Could not allow it." : "Could not deny it.") : MESSAGES[result.outcome],
    );
  };

  if (answered) return null;
  const blocked = busy || offline || gone;
  const dim = blocked ? "cursor-not-allowed opacity-50" : "";
  const deadline = until(prompt.expires_at);

  return (
    <div
      ref={cardRef}
      tabIndex={-1}
      className={`${PROMPT_CARD} border-surface-600 bg-surface-850 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500`}
      role="alertdialog"
      aria-label={`Plugin request from ${prompt.plugin_id}`}
      data-testid="plugin-prompt-card"
    >
      <div className={PROMPT_CARD_HEADER}>
        <Puzzle className="h-3.5 w-3.5 shrink-0 text-text-secondary" />
        <span className={PROMPT_KIND}>Plugin request</span>
        <span
          className="min-w-0 font-mono text-meta text-text-secondary [overflow-wrap:anywhere]"
          data-testid="plugin-prompt-plugin-id"
        >
          {prompt.plugin_id}
        </span>
        <span className="min-w-0 flex-1 truncate text-meta text-text-dim" data-testid="plugin-prompt-plugin">
          {prompt.plugin_name}
        </span>
      </div>
      <div className="min-w-0 break-words px-3 py-2 text-[13px] md:text-body leading-snug">
        <p className="text-text-secondary">
          The plugin asks during its tool call <span className="font-mono">{prompt.tool}</span>:
        </p>
        <div
          className="mt-1.5 rounded-lg border border-surface-600 bg-surface-900 px-2.5 py-2"
          data-testid="plugin-prompt-body"
        >
          <p className="mb-1 text-meta text-text-dim">From the plugin</p>
          <p className="font-medium" data-testid="plugin-prompt-title">
            {prompt.title}
          </p>
          {prompt.summary && <p className="text-text-secondary">{prompt.summary}</p>}
          {(prompt.sessions?.length ?? 0) + (prompt.details?.length ?? 0) > 0 && (
            <dl className="mt-1 grid grid-cols-[fit-content(40%)_minmax(0,1fr)] gap-x-3 gap-y-0.5 [overflow-wrap:anywhere]">
              {prompt.sessions?.map((s) => (
                <div key={`s-${s.session_id}-${s.label}`} className="contents">
                  <dt className="text-text-dim">{s.label}</dt>
                  <dd className="min-w-0">
                    <SessionLink sessionId={s.session_id} testId="plugin-prompt-session">
                      {sessionTitle?.(s.session_id) ?? s.session_id.slice(0, 8)}
                    </SessionLink>
                  </dd>
                </div>
              ))}
              {prompt.details?.map((d, i) => (
                <div key={`d-${i}`} className="contents">
                  <dt className="text-text-dim">{d.label}</dt>
                  <dd className="min-w-0">{d.value}</dd>
                </div>
              ))}
            </dl>
          )}
          {prompt.verbatim && (
            <div className="mt-1.5">
              <p className="text-text-dim">{prompt.verbatim.label}</p>
              <pre
                tabIndex={0}
                aria-label={prompt.verbatim.label}
                className="mt-0.5 max-h-64 overflow-auto whitespace-pre-wrap rounded border border-surface-700 bg-surface-950 p-2 font-mono text-meta"
                data-testid="plugin-prompt-verbatim"
              >
                {prompt.verbatim.text}
              </pre>
            </div>
          )}
        </div>
        <p className="mt-1.5 text-meta text-text-dim">
          Allowing lets the plugin do this. AoE itself changes nothing.
          {deadline && ` Waits until ${deadline}.`}
        </p>
      </div>
      <p
        role="status"
        aria-live="polite"
        data-testid="plugin-prompt-error"
        className={error ? `${PROMPT_ERROR} pb-2` : "sr-only"}
      >
        {error}
      </p>
      {offline && <p className={`${PROMPT_ERROR} pb-2`}>{OFFLINE_TITLE}</p>}
      <div className="flex flex-wrap items-stretch gap-1.5 p-2">
        <button
          type="button"
          disabled={blocked}
          onKeyDown={ignoreRepeat}
          onClick={(e) => void answer(true, e.detail === 0)}
          data-testid="plugin-prompt-allow"
          className={`${PROMPT_PRIMARY} flex-1 ${dim}`}
        >
          Allow
        </button>
        <button
          type="button"
          disabled={blocked}
          onKeyDown={ignoreRepeat}
          onClick={(e) => void answer(false, e.detail === 0)}
          data-testid="plugin-prompt-deny"
          className={`${PROMPT_REFUSE} flex-1 ${dim}`}
        >
          Deny
        </button>
      </div>
    </div>
  );
}
