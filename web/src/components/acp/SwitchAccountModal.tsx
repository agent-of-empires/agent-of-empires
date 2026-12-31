import { useEffect, useEffectEvent, useRef, useState } from "react";
import { useFocusTrap } from "../../hooks/useFocusTrap";
import { useIsCoarsePointer } from "../../hooks/useIsCoarsePointer";
import { fetchAccountTargets } from "../../lib/api";
import type { AuthStatus } from "../../lib/acpTypes";
import type { PoolExhausted } from "../../lib/types";
import { dispatchFocusTerminal } from "../../lib/terminalFocus";
import { CancelButton, ConfirmButton, Dialog } from "../Dialog";
import { CHOICE, CHOICE_SELECTED } from "../../lib/surfaces";

interface Props {
  open: boolean;
  sessionId: string;
  /** The tool (account) the session runs as now. */
  currentTool: string;
  /** What the agent last reported; only its label and plan are shown. */
  authStatus: AuthStatus | null;
  /** Names already fetched by the caller; loaded here when omitted. */
  targets?: readonly string[];
  /** The account an automatic failover is moving to; confirming is blocked meanwhile. */
  failoverTo?: string;
  /** Set while no other failover account is free, so a switch to one would only hit the next limit. */
  poolExhausted?: PoolExhausted;
  /** Starts the switch; the dialog closes at once and the caller shows progress and errors. */
  onSwitch: (tool: string) => void;
  onClose: () => void;
}

/** Says that no other failover account can take over, and which one is known to be free again first. */
export function NoFreeAccount({ exhausted }: { exhausted: PoolExhausted }) {
  if (exhausted.no_other_account) return <>No other account is configured for failover.</>;
  const next = exhausted.next_free;
  if (!next) return <>No other failover account is free right now.</>;
  const at = new Date(next.free_at).toLocaleString([], {
    month: "short",
    day: "numeric",
    hour: "numeric",
    minute: "2-digit",
  });
  return (
    <>
      No other failover account is free right now. Next known to free up: {next.account}, {at}.
    </>
  );
}

/** Picks another account of the same agent to continue the conversation on. */
export function SwitchAccountModal({ open, ...rest }: Props) {
  // Mounted per opening, so each one starts with fresh state.
  return open ? <SwitchAccountDialog {...rest} /> : null;
}

function SwitchAccountDialog({
  sessionId,
  currentTool,
  authStatus,
  targets: given,
  failoverTo,
  poolExhausted,
  onSwitch,
  onClose,
}: Omit<Props, "open">) {
  const [loaded, setLoaded] = useState<string[] | null | undefined>(undefined);
  const [choice, setChoice] = useState<string | null>(null);
  const confirmRef = useRef<HTMLButtonElement>(null);
  const cancelRef = useRef<HTMLButtonElement>(null);
  const dialogRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (given) return;
    let cancelled = false;
    void fetchAccountTargets(sessionId).then((names) => {
      if (!cancelled) setLoaded(names);
    });
    return () => {
      cancelled = true;
    };
  }, [given, sessionId]);

  const targets = given ?? loaded;
  const selected = choice ?? targets?.[0] ?? null;

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose();
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, [onClose]);

  const isCoarse = useIsCoarsePointer();
  // Confirming hides the banner button that opened this, so focus falls back to the composer; not on touch, where it opens the keyboard.
  const restoreFocus = useEffectEvent((previous: HTMLElement | null) => {
    if (previous?.isConnected) previous.focus();
    else if (!isCoarse) dispatchFocusTerminal("composer");
  });
  useEffect(() => {
    const previous = document.activeElement as HTMLElement | null;
    return () => restoreFocus(previous);
  }, []);

  // Confirm is disabled until the names load, so focus Cancel meanwhile and move on once it can take it.
  const ready = !!selected && !failoverTo;
  useEffect(() => {
    const frame = requestAnimationFrame(() => (ready ? confirmRef : cancelRef).current?.focus());
    return () => cancelAnimationFrame(frame);
  }, [ready]);

  // Tab and Shift+Tab wrap instead of reaching the page behind the dialog.
  useFocusTrap(() => dialogRef.current);

  const confirm = () => {
    if (!selected || failoverTo) return;
    onSwitch(selected);
    onClose();
  };

  const identity = [authStatus?.label, authStatus?.account?.plan].filter((d): d is string => !!d);
  const loading = targets === undefined;

  return (
    <Dialog
      id="switch-account"
      testId="switch-account-modal"
      title="Switch account"
      rootRef={dialogRef}
      rootTabIndex={-1}
      describedBy={false}
      panelClassName="md:w-[32rem] md:max-h-[90vh]"
      onDismiss={onClose}
      footer={
        <>
          <CancelButton buttonRef={cancelRef} onClick={onClose} />
          <ConfirmButton
            buttonRef={confirmRef}
            testId="switch-account-confirm"
            onClick={confirm}
            disabled={!selected || !!failoverTo}
          >
            {`Switch to ${selected ?? ""}`}
          </ConfirmButton>
        </>
      }
    >
      <p className="text-[13px] md:text-xs text-text-muted">
        Currently <span className="font-medium text-text-primary">{currentTool}</span>
        {identity.length > 0 && <> ({[...new Set(identity)].join(" · ")})</>}. The conversation continues on the account
        you pick.
      </p>
      <ul className="mt-2 list-disc space-y-1 pl-4 text-[13px] md:text-xs text-text-muted">
        <li>The transcript is copied into the other account&apos;s store; the original stays where it is.</li>
        <li>The next turn runs uncached on the new account, so it can take longer and use more of its limit.</li>
      </ul>

      {loading ? (
        <div className="mt-4 text-meta text-text-secondary">Loading accounts...</div>
      ) : !targets || targets.length === 0 ? (
        <div className="mt-4 text-meta text-text-secondary" data-testid="switch-account-empty">
          {targets === null
            ? "Couldn't list the accounts. Reload to try again."
            : "No other account can take this conversation over. Declare another tool for the same agent with its own agent_config_dir in the aoe config."}
        </div>
      ) : (
        <ul className="mt-4 max-h-64 space-y-1.5 overflow-y-auto">
          {targets.map((name) => (
            <li key={name}>
              <label
                className={`${selected === name ? CHOICE_SELECTED : CHOICE} flex cursor-pointer items-center gap-3 text-[15px] md:text-sm`}
              >
                <input
                  type="radio"
                  name="account-target"
                  value={name}
                  checked={selected === name}
                  onChange={() => setChoice(name)}
                />
                {name}
              </label>
            </li>
          ))}
        </ul>
      )}

      {poolExhausted && !failoverTo && (
        <div className="mt-3 text-xs md:text-meta text-text-secondary" data-testid="switch-account-none-free">
          <NoFreeAccount exhausted={poolExhausted} />
          {!poolExhausted.no_other_account && " Switching to one of them will most likely hit a limit again."}
        </div>
      )}
      {failoverTo && (
        <div className="mt-3 text-xs md:text-meta text-text-muted" data-testid="switch-account-failover">
          Already switching to {failoverTo}. Wait for it to finish before choosing an account.
        </div>
      )}
    </Dialog>
  );
}
