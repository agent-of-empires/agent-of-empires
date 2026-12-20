import { ShieldAlert } from "lucide-react";
import { useEffect, useId, useRef, useState } from "react";

import { useIsCoarsePointer } from "../../hooks/useIsCoarsePointer";
import { restartSession } from "../../lib/api";
import { dispatchFocusTerminal } from "../../lib/terminalFocus";
import type { ShellMode } from "../PairedTerminal";
import { Spinner } from "../Dialog";
import { useOutsideDismiss } from "../useOutsideDismiss";
import { signInSteps } from "./signInSteps";
import { useCopy } from "./useCopy";

/** What the sign-in popover needs from the Structured view it sits in. */
export interface SignInContext {
  sessionId: string;
  /** Registry key of the Agent; picks its steps. */
  agent: string | null | undefined;
  agentName: string;
  sandboxed: boolean;
  /** Omitted where the paired terminal can't be used. */
  onOpenTerminal?: (mode: ShellMode) => void;
  canRestart: boolean;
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

export type SignInPanelPlacement = "popover" | "fixed";

/** The composer's Not logged in label: a button that opens the Agent's sign-in steps. */
export function SignInButton({
  label,
  explanation,
  signIn,
  panelPlacement = "popover",
}: {
  label: string;
  explanation: string;
  signIn?: SignInContext;
  panelPlacement?: SignInPanelPlacement;
}) {
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLSpanElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const popoverId = useId();
  const descriptionId = useId();
  useOutsideDismiss(open, [ref], () => setOpen(false));
  const close = () => {
    setOpen(false);
    triggerRef.current?.focus();
  };
  return (
    <span
      ref={ref}
      className="relative inline-flex"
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
        onClick={() => setOpen((o) => !o)}
        className="inline-flex min-h-8 max-w-[12rem] items-center gap-1 rounded-md border border-status-error/50 px-2 text-[11px] md:text-meta text-status-error-text transition-colors hover:bg-surface-800"
      >
        <ShieldAlert className="size-3 shrink-0" aria-hidden />
        <span className="truncate">{label}</span>
      </button>
      <span id={descriptionId} className="sr-only">
        {explanation}
      </span>
      {open && <SignInPanel id={popoverId} signIn={signIn} onLeave={() => setOpen(false)} placement={panelPlacement} />}
    </span>
  );
}

function SignInPanel({
  id,
  signIn,
  onLeave,
  placement,
}: {
  id: string;
  signIn?: SignInContext;
  onLeave: () => void;
  placement: SignInPanelPlacement;
}) {
  const headingId = useId();
  const name = signIn?.agentName ?? "The Agent";
  const sandboxed = signIn?.sandboxed ?? false;
  const steps = signInSteps(signIn?.agent, name, sandboxed);
  const [copied, copy] = useCopy();
  const [restart, setRestart] = useState<{ state: "idle" | "restarting" | "failed"; message?: string }>({
    state: "idle",
  });
  const isCoarse = useIsCoarsePointer();
  const panelRef = useRef<HTMLDivElement>(null);
  const mounted = useRef(false);
  useEffect(() => {
    mounted.current = true;
    // Into the dialog, so a screen reader announces it.
    panelRef.current?.focus();
    return () => {
      mounted.current = false;
    };
  }, []);
  const restartAgent = async (sessionId: string) => {
    setRestart({ state: "restarting" });
    const result = await restartSession(sessionId);
    // A panel closed meanwhile must not close the one opened after it.
    if (!mounted.current) return;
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
        placement === "fixed"
          ? "fixed inset-x-4 bottom-[max(1rem,env(safe-area-inset-bottom))] z-50 mx-auto max-h-[70dvh] w-auto max-w-sm overflow-y-auto"
          : "absolute bottom-full left-0 z-30 mb-2 w-80 max-w-[calc(100vw-2rem)]",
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
