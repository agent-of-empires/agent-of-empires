import { useRef, useState } from "react";
import { updateSettings } from "../lib/api";
import { copyPrompt } from "../lib/suggestionPlan";
import type { StartedSession } from "../lib/types";
import { BUTTON_INLINE } from "../lib/surfaces";

const FOLDER = "agent_folder_not_trusted";
/** The same dialog with pre-trust in effect: a new Session would ask again, so it is trusted in place. */
const FOLDER_REFUSED = "agent_folder_trust_refused";

/** The server's message names config keys; the codes it knows get one plain sentence instead. */
const PLAIN: Record<string, string> = {
  [FOLDER]: "Claude Code is asking whether to trust this folder, so the prompt was not typed.",
  [FOLDER_REFUSED]:
    "Claude Code is asking whether to trust this folder although pre-trust is on: AoE could not mark it trusted, and the Daemon log may say why. The prompt was not typed.",
  agent_bypass_not_accepted:
    "Claude Code is waiting for Bypass Permissions to be accepted once. Open the Session and accept it.",
};

/**
 * Why a Session's initial prompt was not typed. For an untrusted folder it offers to turn on
 * `pre_trust_agent_folders` after saying what that also allows, then Try again when given.
 */
export function PromptBlockedNote({
  label,
  code,
  message,
  onTryAgain,
  inSession = false,
  onCopyPrompt,
  disabled = false,
  live = "alert",
}: {
  label: string;
  code?: string | null;
  message: string;
  /** Starts a fresh Session; without it the note says how to go on in this one. */
  onTryAgain?: () => Promise<unknown> | void;
  /** Shown on the Session page, where the terminal is right there. */
  inSession?: boolean;
  /** Copies the prompt to paste once the folder is trusted. */
  onCopyPrompt?: () => void;
  disabled?: boolean;
  /** Rows re-render on every poll, so they announce politely. */
  live?: "alert" | "status";
}) {
  const [step, setStep] = useState<"idle" | "confirm" | "saving" | "on" | "failed">("idle");
  const [retrying, setRetrying] = useState(false);
  // Back from the confirmation, focus returns to the button that opened it.
  const [returned, setReturned] = useState(false);
  const tryAgain = async () => {
    if (retrying || !onTryAgain) return;
    setRetrying(true);
    try {
      await onTryAgain();
    } finally {
      setRetrying(false);
    }
  };
  const root = useRef<HTMLDivElement>(null);
  const turnOn = async () => {
    setStep("saving");
    const outcome = await updateSettings({ session: { pre_trust_agent_folders: true } });
    setStep(outcome === "committed" ? "on" : "failed");
    // Focus the user moved elsewhere while the save was pending stays there.
    const active = document.activeElement;
    setReturned(active === document.body || !!root.current?.contains(active));
  };
  const actions = code === FOLDER && !disabled;
  return (
    <div ref={root} className="text-meta text-status-warning-text">
      <p role={live} className="break-words">
        {label}: {(code && PLAIN[code]) || message}
      </p>
      {(code === FOLDER || code === FOLDER_REFUSED) && (
        <p>
          {inSession
            ? "Choose \u201cYes, I trust this folder\u201d in the terminal, then type the prompt."
            : "Open the Session and choose \u201cYes, I trust this folder\u201d, then paste the prompt."}
          {onCopyPrompt && !disabled && (
            <>
              {" "}
              <button type="button" className={BUTTON_INLINE} onClick={onCopyPrompt}>
                Copy prompt
              </button>
            </>
          )}
        </p>
      )}
      {actions && (step === "idle" || step === "failed") && (
        <p className="text-text-secondary">
          {step === "failed" && <span>Couldn&apos;t turn on pre-trust. </span>}
          Or trust every folder AoE starts Claude Code in:{" "}
          <button type="button" className={BUTTON_INLINE} onClick={() => setStep("confirm")} autoFocus={returned}>
            Turn on pre-trust
          </button>
        </p>
      )}
      {actions && (step === "confirm" || step === "saving") && (
        <p className="text-text-secondary">
          This turns on Pre-trust agent folders: Claude Code will trust each folder AoE starts it in, which also runs
          the repo&apos;s own .claude/settings.json hooks.{" "}
          {/* Focus follows the step, since the button that had it is gone. */}
          <button
            type="button"
            className={BUTTON_INLINE}
            disabled={step === "saving"}
            onClick={() => void turnOn()}
            autoFocus
          >
            Turn on
          </button>{" "}
          <button
            type="button"
            className={BUTTON_INLINE}
            disabled={step === "saving"}
            onClick={() => {
              setStep("idle");
              setReturned(true);
            }}
          >
            Cancel
          </button>
        </p>
      )}
      {actions &&
        step === "on" &&
        (onTryAgain ? (
          <p className="text-text-secondary">
            Pre-trust is on.{" "}
            <button
              type="button"
              className={BUTTON_INLINE}
              disabled={retrying}
              onClick={() => void tryAgain()}
              autoFocus
            >
              Try again
            </button>{" "}
            moves this Session to Trash and starts a new one.
          </p>
        ) : (
          <p className="text-text-secondary">
            Pre-trust is on: new Sessions start trusted. Trust this folder in the terminal to go on.
          </p>
        ))}
    </div>
  );
}

/** A started suggestion's row note: nothing unless its Session's prompt was not typed. */
export function StartedPromptNote({
  session,
  onTryAgain,
  disabled,
}: {
  session?: StartedSession;
  onTryAgain: () => Promise<unknown>;
  disabled: boolean;
}) {
  if (!session?.initial_prompt_error) return null;
  return (
    <div className="mt-0.5">
      <PromptBlockedNote
        label="Prompt not sent"
        code={session.initial_prompt_error_code}
        message={session.initial_prompt_error}
        // Redoing from the preset would drop a Start with changes Session's own prompt, agent or project.
        onTryAgain={session.started_via === "start" ? onTryAgain : undefined}
        // The prompt this Start sent, kept by the server; a later preset edit can't change it.
        onCopyPrompt={
          session.started_via === "start" && session.initial_prompt
            ? () => void copyPrompt(session.initial_prompt!)
            : undefined
        }
        disabled={disabled}
        live="status"
      />
    </div>
  );
}
