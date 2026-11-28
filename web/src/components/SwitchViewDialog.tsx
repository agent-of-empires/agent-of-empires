import { useEffect, useRef, useState, type ReactNode } from "react";
import { flushSync } from "react-dom";
import { switchViewCopy, terminalSwitchPlan, type TerminalSwitchPlan } from "../lib/acpKeepContext";
import { acpDisable, acpTerminalCheck, type TerminalCheck } from "../lib/api";
import { CancelButton, ConfirmButton, Dialog } from "./Dialog";
import { useBusyAction, useConfirmKeys, useDialogFocus } from "./dialogHooks";

type Props = {
  sessionTitle: string;
  onCancel: () => void;
} & (
  | {
      toStructured: true;
      /** Whether the pairing preserves the conversation; drives the copy. */
      keepsContext: boolean;
      onConfirm: () => Promise<void>;
    }
  | {
      toStructured: false;
      sessionId: string;
      /** The switch succeeded; the caller closes the dialog. */
      onSwitched: () => void;
    }
);

export function SwitchViewDialog(props: Props) {
  return props.toStructured ? (
    <ToStructuredDialog {...props} />
  ) : (
    <ToTerminalDialog
      sessionTitle={props.sessionTitle}
      sessionId={props.sessionId}
      onSwitched={props.onSwitched}
      onCancel={props.onCancel}
    />
  );
}

function Frame({
  title,
  confirmLabel,
  switching,
  confirmDisabled,
  buttonRef,
  cancelRef,
  onConfirm,
  onCancel,
  children,
}: {
  title: string;
  confirmLabel: string;
  switching: boolean;
  confirmDisabled: boolean;
  buttonRef: React.RefObject<HTMLButtonElement | null>;
  cancelRef?: React.RefObject<HTMLButtonElement | null>;
  onConfirm: () => void;
  onCancel: () => void;
  children: ReactNode;
}) {
  return (
    <Dialog
      id="switch-view-dialog"
      title={title}
      onDismiss={onCancel}
      footer={
        <>
          <CancelButton buttonRef={cancelRef} onClick={onCancel} disabled={switching} />
          <ConfirmButton
            buttonRef={buttonRef}
            onClick={onConfirm}
            busy={switching}
            disabled={confirmDisabled}
            testId="switch-view-confirm"
          >
            {switching ? "Switching..." : confirmLabel}
          </ConfirmButton>
        </>
      }
    >
      {children}
    </Dialog>
  );
}

function ToStructuredDialog({
  sessionTitle,
  keepsContext,
  onConfirm,
  onCancel,
}: {
  sessionTitle: string;
  keepsContext: boolean;
  onConfirm: () => Promise<void>;
  onCancel: () => void;
}) {
  const [switching, handleConfirm] = useBusyAction(onConfirm);
  const confirmButtonRef = useRef<HTMLButtonElement | null>(null);
  const copy = switchViewCopy(keepsContext);
  useDialogFocus(confirmButtonRef);
  useConfirmKeys(onCancel, handleConfirm, switching);

  return (
    <Frame
      title={copy.title}
      confirmLabel={copy.confirmLabel}
      switching={switching}
      confirmDisabled={false}
      buttonRef={confirmButtonRef}
      onConfirm={handleConfirm}
      onCancel={onCancel}
    >
      <p className="text-[13px] text-text-secondary">
        <span className="font-mono text-text-primary">{sessionTitle}</span>: {copy.body}
      </p>
    </Frame>
  );
}

type Check =
  | { status: "loading" }
  | { status: "failed"; message: string }
  | { status: "ready"; data: TerminalCheck; plan: TerminalSwitchPlan };

function ToTerminalDialog({
  sessionTitle,
  sessionId,
  onSwitched,
  onCancel,
}: {
  sessionTitle: string;
  sessionId: string;
  onSwitched: () => void;
  onCancel: () => void;
}) {
  const [check, setCheck] = useState<Check>({ status: "loading" });
  const [switching, setSwitching] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const confirmButtonRef = useRef<HTMLButtonElement | null>(null);
  const cancelButtonRef = useRef<HTMLButtonElement | null>(null);
  const plan = check.status === "ready" ? check.plan : null;
  const canConfirm = plan !== null && !plan.confirmDisabled;

  useEffect(() => {
    const controller = new AbortController();
    void acpTerminalCheck(sessionId, controller.signal).then((result) => {
      if (controller.signal.aborted) return;
      const next: Check = result.ok
        ? { status: "ready", data: result.data, plan: terminalSwitchPlan(result.data) }
        : { status: "failed", message: result.message ?? "Couldn't check whether the conversation carries over." };
      // The button stays disabled, and unfocusable, until the check lands.
      flushSync(() => setCheck(next));
      const active = document.activeElement;
      const unfocused = !active || active === document.body || active.getAttribute("role") === "dialog";
      if (unfocused && next.status === "ready" && !next.plan.confirmDisabled) confirmButtonRef.current?.focus();
    });
    return () => controller.abort();
  }, [sessionId]);

  const handleConfirm = async () => {
    if (!plan || !canConfirm || switching) return;
    setSwitching(true);
    setError(null);
    const fresh = await acpTerminalCheck(sessionId);
    if (!fresh.ok) {
      setSwitching(false);
      return setError(fresh.message ?? "Couldn't check whether the conversation carries over.");
    }
    if (
      check.status === "ready" &&
      (fresh.data.context !== check.data.context || fresh.data.reason !== check.data.reason)
    ) {
      setCheck({ status: "ready", data: fresh.data, plan: terminalSwitchPlan(fresh.data) });
      setSwitching(false);
      return;
    }
    const result = await acpDisable(sessionId, plan.conversation);
    if (result.ok) return onSwitched();
    setSwitching(false);
    setError(result.message ?? "Failed to switch to terminal");
  };

  const cancel = () => {
    if (!switching) onCancel();
  };

  useDialogFocus(cancelButtonRef);
  useConfirmKeys(cancel, handleConfirm, switching || !canConfirm);

  const body =
    plan?.body ?? (check.status === "failed" ? check.message : "Checking whether the conversation carries over...");
  return (
    <Frame
      title="Switch to terminal"
      confirmLabel={plan?.confirmLabel ?? "Switch to terminal"}
      switching={switching}
      confirmDisabled={!canConfirm}
      buttonRef={confirmButtonRef}
      cancelRef={cancelButtonRef}
      onConfirm={handleConfirm}
      onCancel={cancel}
    >
      <p className="text-[13px] text-text-secondary" role={check.status === "failed" ? "alert" : undefined}>
        <span className="font-mono text-text-primary">{sessionTitle}</span>: {body}
      </p>
      {error && (
        <p role="alert" className="mt-2 text-[13px] text-status-error">
          {error}
        </p>
      )}
    </Frame>
  );
}
