import { useEffect, useRef, useState, type ReactNode } from "react";
import { flushSync } from "react-dom";
import { switchViewCopy, terminalSwitchPlan, type TerminalSwitchPlan } from "../lib/acpKeepContext";
import { acpDisable, acpTerminalCheck, type TerminalCheck } from "../lib/api";
import { CancelButton, ConfirmButton, Dialog } from "./Dialog";
import { reportError } from "../lib/toastBus";
import { useBusyAction, useCloseOnBuild, useConfirmKeys, useDialogFocus } from "./dialogHooks";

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
      refreshSession: (id: string) => Promise<boolean>;
      isSandboxed?: boolean;
      /** The Session is building its sandbox image. */
      building?: boolean;
      /** The user confirmed; the switch request has not been sent yet. */
      onConfirm?: () => void;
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
      refreshSession={props.refreshSession}
      onConfirm={props.onConfirm}
      onSwitched={props.onSwitched}
      isSandboxed={props.isSandboxed}
      building={props.building}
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
      <p className="text-[13px] md:text-body text-text-secondary">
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
  refreshSession,
  onConfirm,
  onSwitched,
  onCancel,
  isSandboxed = false,
  building = false,
}: {
  sessionTitle: string;
  sessionId: string;
  refreshSession: (id: string) => Promise<boolean>;
  isSandboxed?: boolean;
  building?: boolean;
  onConfirm?: () => void;
  onSwitched: () => void;
  onCancel: () => void;
}) {
  const [check, setCheck] = useState<Check>({ status: "loading" });
  const [switching, setSwitching] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [offerFresh, setOfferFresh] = useState(false);
  const [outcomeUnknown, setOutcomeUnknown] = useState(false);
  const confirmButtonRef = useRef<HTMLButtonElement | null>(null);
  const cancelButtonRef = useRef<HTMLButtonElement | null>(null);
  const userMovedFocus = useRef(false);
  const plan = check.status === "ready" ? check.plan : null;
  const canConfirm = plan !== null && !plan.confirmDisabled && !outcomeUnknown;

  useEffect(() => {
    const controller = new AbortController();
    void acpTerminalCheck(sessionId, controller.signal).then((result) => {
      if (controller.signal.aborted) return;
      const next: Check = result.ok
        ? { status: "ready", data: result.data, plan: terminalSwitchPlan(result.data) }
        : { status: "failed", message: result.message ?? "Couldn't check whether the conversation carries over." };
      // The button stays disabled, and unfocusable, until the check lands.
      flushSync(() => setCheck(next));
      if (!userMovedFocus.current && next.status === "ready" && !next.plan.confirmDisabled)
        confirmButtonRef.current?.focus();
    });
    return () => controller.abort();
  }, [sessionId]);

  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);
  // Continue can refuse after preparation. Keep the dialog to offer guarded Fresh recovery.
  const awaitingSandboxContinue = switching && isSandboxed && !offerFresh && plan?.conversation === "continue";
  useCloseOnBuild(switching && !outcomeUnknown && !awaitingSandboxContinue, building, onCancel);

  const handleConfirm = async () => {
    if (check.status !== "ready" || !plan || !canConfirm || switching) return;
    setSwitching(true);
    setError(null);
    onConfirm?.();
    const { context, reason } = check.data;
    const conversation = offerFresh ? "fresh" : plan.conversation;
    const result = await acpDisable(sessionId, conversation, { context, reason }, offerFresh);
    if (result.ok) return onSwitched();
    if (result.outcomeUnknown) {
      if (mountedRef.current) setOutcomeUnknown(true);
      // Read the canonical Session even if the build already dismissed the dialog.
      const refreshed = await refreshSession(sessionId).catch(() => false);
      const message = `The switch outcome is unknown. It may still be running. ${
        refreshed ? "Check the refreshed Session." : "Refresh the dashboard and check the Session."
      }`;
      if (!mountedRef.current) return reportError(`${sessionTitle}: ${message}`);
      flushSync(() => {
        setSwitching(false);
        setError(message);
      });
      cancelButtonRef.current?.focus();
      return;
    }
    const report = () =>
      reportError(`Couldn't switch ${sessionTitle} to terminal: ${result.message ?? "please try again."}`);
    if (!mountedRef.current) return report();
    if (result.code === "plan_changed") {
      const fresh = await acpTerminalCheck(sessionId);
      if (!mountedRef.current) return report();
      setOfferFresh(false);
      setSwitching(false);
      if (fresh.ok) {
        setError(result.message ?? "What this switch does changed since you checked; review it and confirm again");
        return setCheck({ status: "ready", data: fresh.data, plan: terminalSwitchPlan(fresh.data) });
      }
      return setCheck({
        status: "failed",
        message: fresh.message ?? "Couldn't check whether the conversation carries over.",
      });
    }
    if (
      conversation === "continue" &&
      result.code === "managed_resume_refused" &&
      (result.managedResumeCause === "previous_probe_failed" ||
        result.managedResumeCause === "previous_probe_failed_in_sandbox_transcript")
    ) {
      flushSync(() => {
        setOfferFresh(true);
        setSwitching(false);
        setError(result.message ?? "The previous terminal resume probe failed.");
      });
      cancelButtonRef.current?.focus();
      return;
    }
    setSwitching(false);
    setError(result.message ?? "Failed to switch to terminal");
  };

  const cancel = () => {
    if (!switching) onCancel();
  };

  useDialogFocus(cancelButtonRef);
  // Registered after the automatic Cancel focus, so any later focus change is the user's.
  useEffect(() => {
    const onFocusIn = () => (userMovedFocus.current = true);
    document.addEventListener("focusin", onFocusIn);
    return () => document.removeEventListener("focusin", onFocusIn);
  }, []);
  // Fresh requires activating its button, not the dialog's default Enter shortcut.
  useConfirmKeys(cancel, handleConfirm, switching || !canConfirm || offerFresh);

  const body = offerFresh
    ? "Start a new conversation in the terminal without deleting the original. This changes the Session's runtime for every client."
    : (plan?.body ?? (check.status === "failed" ? check.message : "Checking whether the conversation carries over..."));
  return (
    <Frame
      title="Switch to terminal"
      confirmLabel={offerFresh ? "Fresh" : (plan?.confirmLabel ?? "Switch to terminal")}
      switching={switching}
      confirmDisabled={!canConfirm}
      buttonRef={confirmButtonRef}
      cancelRef={cancelButtonRef}
      onConfirm={handleConfirm}
      onCancel={cancel}
    >
      <p
        className="text-[13px] md:text-body text-text-secondary"
        role={check.status === "failed" ? "alert" : undefined}
      >
        <span className="font-mono text-text-primary">{sessionTitle}</span>: {body}
      </p>
      <div role="status">
        {switching && outcomeUnknown ? (
          <p className="mt-2 text-meta text-text-secondary">Refreshing Session...</p>
        ) : (
          awaitingSandboxContinue &&
          building && <p className="mt-2 text-meta text-text-secondary">Building sandbox image...</p>
        )}
      </div>
      {error && (
        <p role="alert" className="mt-2 text-[13px] md:text-body text-status-error">
          {error}
        </p>
      )}
    </Frame>
  );
}
