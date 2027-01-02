import { ShieldAlert } from "lucide-react";
import { useEffect, useId, useRef, useState, useContext } from "react";

import { useIsCoarsePointer } from "../../hooks/useIsCoarsePointer";
import { restartSession } from "../../lib/api";
import { reportRestartFailed } from "../../lib/toastBus";
import { SandboxImageBuildingContext, SessionTitleContext, useCloseOnBuild } from "../dialogHooks";
import { dispatchFocusTerminal } from "../../lib/terminalFocus";
import type { ShellMode } from "../PairedTerminal";
import { Spinner } from "../Dialog";
import { useOutsideDismiss } from "../useOutsideDismiss";
import { useAgentProfile } from "../../lib/agentProfileContext";
import { signInSteps } from "./signInSteps";
import { useCopy } from "./useCopy";

/** What the sign-in popover needs from the Structured view it sits in. */
export interface SignInContext {
  sessionId: string;
  agentName: string;
  sandboxed: boolean;
  /** Omitted where the paired terminal can't be used. */
  onOpenTerminal?: (mode: ShellMode) => void;
  canRestart: boolean;
  /** A message the signed-out Agent left unanswered: the steps open by themselves, once for each. */
  unansweredPromptId?: string | null;
}

const ACTION_CLASS =
  "inline-flex min-h-8 items-center gap-1.5 rounded-md border border-surface-700 bg-surface-900 px-2.5 text-xs md:text-meta text-text-secondary transition-colors hover:bg-surface-800 hover:text-text-primary disabled:opacity-60";

function Code({ children }: { children: React.ReactNode }) {
  return <code className="rounded bg-surface-950 px-1 font-mono text-[12px] md:text-meta">{children}</code>;
}

/**
 * The API key route. `aoe serve` reads its environment only at start, and a running Agent keeps
 * the one it started with across that restart, so the Agent must restart after it too.
 */
export function ApiKeyAlternative({ apiKeyEnv, then }: { apiKeyEnv: string | null; then: React.ReactNode }) {
  return (
    <>
      Or set {apiKeyEnv ? <Code>{apiKeyEnv}</Code> : "its API key"} in the environment that runs <Code>aoe serve</Code>,
      restart <Code>aoe serve</Code>, then {then}.
    </>
  );
}

/** Above the button, across the composer (where the button can sit too far right for the popover), or over a sheet. */
export type SignInPanelPlacement = "popover" | "composer" | "fixed";

const PLACEMENT_CLASS: Record<SignInPanelPlacement, string> = {
  popover: "absolute bottom-full left-0 z-30 mb-2 w-80 max-w-[calc(100vw-2rem)]",
  composer: "absolute inset-x-0 bottom-full z-30 mb-2 max-h-[50dvh] overflow-y-auto",
  fixed:
    "fixed inset-x-4 bottom-[max(1rem,env(safe-area-inset-bottom))] z-50 mx-auto max-h-[70dvh] w-auto max-w-sm overflow-y-auto",
};

/** The composer's Not logged in label: a button that opens the Agent's sign-in steps, which an unanswered message also does. */
export function SignInButton({
  label,
  explanation,
  signIn,
  panelPlacement = "popover",
  closedFor = null,
  onClosedFor,
}: {
  label: string;
  explanation: string;
  signIn?: SignInContext;
  panelPlacement?: SignInPanelPlacement;
  /** The unanswered message whose steps were closed. */
  closedFor?: string | null;
  /** Omitted where the steps open only on a click. */
  onClosedFor?: (promptId: string) => void;
}) {
  const unanswered = onClosedFor ? (signIn?.unansweredPromptId ?? null) : null;
  const [openedByUser, setOpenedByUser] = useState(false);
  const open = openedByUser || (unanswered !== null && unanswered !== closedFor);
  const leave = () => {
    setOpenedByUser(false);
    if (unanswered !== null) onClosedFor?.(unanswered);
  };
  const ref = useRef<HTMLSpanElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const popoverId = useId();
  const descriptionId = useId();
  useOutsideDismiss(open, [ref], leave);
  const close = () => {
    leave();
    triggerRef.current?.focus();
  };
  return (
    <span
      ref={ref}
      className={panelPlacement === "composer" ? "inline-flex" : "relative inline-flex"}
      onKeyDown={(e) => {
        if (e.key !== "Escape" || !open) return;
        // Keeps the composer's own Escape handling out of it.
        e.stopPropagation();
        close();
      }}
    >
      <button
        ref={triggerRef}
        type="button"
        data-testid="composer-auth-status"
        data-auth-kind="none"
        aria-haspopup="dialog"
        aria-expanded={open}
        aria-controls={open ? popoverId : undefined}
        aria-describedby={descriptionId}
        onClick={() => (open ? leave() : setOpenedByUser(true))}
        className="inline-flex min-h-8 max-w-[12rem] items-center gap-1 rounded-md border border-status-error/50 px-2 text-[11px] md:text-meta text-status-error-text transition-colors hover:bg-surface-800 pointer-coarse:min-h-11"
      >
        <ShieldAlert className="size-3 shrink-0" aria-hidden />
        <span className="truncate">{label}</span>
      </button>
      <span id={descriptionId} className="sr-only">
        {explanation}
      </span>
      {open && !openedByUser && (
        <span role="alert" className="sr-only">
          {signIn?.agentName} isn't signed in, so it didn't answer. The sign-in steps are open.
        </span>
      )}
      {open && (
        <SignInPanel
          id={popoverId}
          signIn={signIn}
          takeFocus={openedByUser}
          onLeave={leave}
          placement={panelPlacement}
        />
      )}
    </span>
  );
}

function SignInPanel({
  id,
  signIn,
  takeFocus,
  onLeave,
  placement,
}: {
  id: string;
  signIn?: SignInContext;
  /** False where the steps opened by themselves: the user may be typing the next message. */
  takeFocus: boolean;
  onLeave: () => void;
  placement: SignInPanelPlacement;
}) {
  const headingId = useId();
  const name = signIn?.agentName ?? "The Agent";
  const sandboxed = signIn?.sandboxed ?? false;
  const steps = signInSteps(useAgentProfile().sign_in, name, sandboxed);
  const [copied, copy] = useCopy();
  const [restart, setRestart] = useState<{ state: "idle" | "restarting" | "failed"; message?: string }>({
    state: "idle",
  });
  const isCoarse = useIsCoarsePointer();
  const panelRef = useRef<HTMLDivElement>(null);
  const mounted = useRef(false);
  const sessionTitle = useContext(SessionTitleContext);
  useCloseOnBuild(restart.state === "restarting", useContext(SandboxImageBuildingContext), onLeave);
  useEffect(() => {
    mounted.current = true;
    // Into the dialog, so a screen reader announces it.
    if (takeFocus) panelRef.current?.focus();
    return () => {
      mounted.current = false;
    };
    // Only how it opened counts.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
  const restartAgent = async (sessionId: string) => {
    setRestart({ state: "restarting" });
    const result = await restartSession(sessionId);
    // A panel closed meanwhile must not close the one opened after it.
    if (!mounted.current) {
      if (!result.ok) reportRestartFailed(sessionTitle, result.message);
      return;
    }
    if (result.ok) {
      onLeave();
      // The Restart button is gone, so focus would fall to the body; not on touch, where it opens the keyboard.
      if (!isCoarse) dispatchFocusTerminal("composer");
    } else setRestart({ state: "failed", message: result.message });
  };
  return (
    <div
      ref={panelRef}
      id={id}
      role="dialog"
      tabIndex={-1}
      aria-labelledby={headingId}
      data-testid="sign-in-popover"
      className={[
        PLACEMENT_CLASS[placement],
        "rounded-lg border border-surface-700 bg-surface-850 p-3 text-meta text-text-secondary shadow-xl focus:outline-none",
      ].join(" ")}
    >
      <h2 id={headingId} className="text-sm font-medium text-text-primary">
        {name} isn't signed in
      </h2>
      {steps.command ? (
        <>
          <p className="mt-2">Run this in a {sandboxed ? "Container" : "host"} terminal:</p>
          <div className="mt-1 flex items-center gap-2 rounded-md border border-surface-700 bg-surface-950 py-1 pl-2 pr-1">
            <code
              data-testid="sign-in-command"
              className="min-w-0 flex-1 break-all font-mono text-[12px] md:text-meta text-text-primary"
            >
              {steps.command}
            </code>
            <button type="button" className={ACTION_CLASS} onClick={() => void copy(steps.command!)}>
              {copied ? "Copied" : "Copy command"}
            </button>
          </div>
          <p className="mt-2">
            Then restart the Agent so it reads the new sign-in.{" "}
            <ApiKeyAlternative apiKeyEnv={steps.apiKeyEnv} then="restart the Agent" />
          </p>
        </>
      ) : (
        <p className="mt-2">
          Sign in to {name}, then restart the Agent. <ApiKeyAlternative apiKeyEnv={null} then="restart the Agent" />
        </p>
      )}
      {(signIn?.onOpenTerminal || signIn?.canRestart) && (
        <div className="mt-3 flex flex-wrap gap-2">
          {signIn.onOpenTerminal && (
            <button
              type="button"
              className={ACTION_CLASS}
              onClick={() => {
                signIn.onOpenTerminal?.(sandboxed ? "container" : "host");
                onLeave();
              }}
            >
              Open Terminal
            </button>
          )}
          {signIn.canRestart && (
            <button
              type="button"
              className={ACTION_CLASS}
              disabled={restart.state === "restarting"}
              aria-busy={restart.state === "restarting"}
              onClick={() => void restartAgent(signIn.sessionId)}
            >
              {restart.state === "restarting" && <Spinner />}
              {restart.state === "restarting" ? "Restarting…" : "Restart Agent"}
            </button>
          )}
        </div>
      )}
      {restart.state === "failed" && (
        <p role="status" className="mt-2 text-status-error-text">
          Couldn't restart the Agent{restart.message ? `: ${restart.message}` : "."}
        </p>
      )}
    </div>
  );
}
