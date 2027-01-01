import { useEffect, useRef, useState, type RefObject } from "react";
import { recreateSessionContainer } from "../../lib/api";
import { reportError, reportInfo } from "../../lib/toastBus";
import { CancelButton, ConfirmButton, Dialog } from "../Dialog";
import { useCloseOnBuild, useConfirmKeys, useDialogFocus } from "../dialogHooks";

/** Sessions with a recreate in flight, which outlives its dialog once the image build closes it. */
const inFlight = new Set<string>();

/** Confirms the one action that discards a sandboxed session's container; it stays open on a refusal. */
export function RecreateContainerDialog({
  sessionId,
  sessionTitle,
  onClose,
  onRecreated,
  returnTo,
  building = false,
}: {
  sessionId: string;
  sessionTitle: string;
  onClose: () => void;
  /** The Daemon accepted the recreate and is restarting the Agent. */
  onRecreated?: () => void;
  /** Where focus returns on close, read then; the button that opened it otherwise. */
  returnTo?: RefObject<HTMLElement | null>;
  /** The Session is building its sandbox image. */
  building?: boolean;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // A ref, not state, so an Enter+click double fire sends one request.
  const sendingRef = useRef(false);
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);
  useCloseOnBuild(busy, building, onClose);
  const confirm = async () => {
    if (sendingRef.current) return;
    if (inFlight.has(sessionId)) {
      return setError("This Session's container is already being recreated. Wait for it to finish.");
    }
    sendingRef.current = true;
    setBusy(true);
    setError(null);
    inFlight.add(sessionId);
    const result = await recreateSessionContainer(sessionId);
    inFlight.delete(sessionId);
    sendingRef.current = false;
    setBusy(false);
    if (result.ok) {
      reportInfo(`Restarting ${sessionTitle} on a new container…`);
      onRecreated?.();
      if (mountedRef.current) onClose();
    } else if (mountedRef.current) {
      setError(`Recreate container: ${result.message ?? "The server refused the request."}`);
    } else {
      reportError(`Recreate ${sessionTitle}'s container: ${result.message ?? "The server refused the request."}`);
    }
  };
  const confirmButtonRef = useRef<HTMLButtonElement | null>(null);
  useDialogFocus(confirmButtonRef, false, returnTo);
  useConfirmKeys(onClose, () => void confirm(), busy);

  return (
    <Dialog
      id="recreate-container-dialog"
      title="Recreate container"
      onDismiss={onClose}
      footer={
        <>
          <CancelButton onClick={onClose} disabled={busy} />
          <ConfirmButton
            buttonRef={confirmButtonRef}
            onClick={() => void confirm()}
            busy={busy}
            testId="recreate-container-confirm"
            tone="danger"
          >
            {busy ? "Recreating…" : "Recreate container"}
          </ConfirmButton>
        </>
      }
    >
      <p className="text-[13px] md:text-body text-text-secondary">
        Recreate this Session&apos;s container from the current image? Files outside the Working directory and the
        Sandbox&apos;s mounted folders are lost, including anything installed inside the container.
      </p>
      <p className="mt-2 text-[13px] md:text-body text-text-secondary">
        <span className="font-mono text-text-primary">{sessionTitle}</span> restarts: a running turn stops, and the
        conversation resumes as it does on a restart.
      </p>
      {error && (
        <p role="alert" className="mt-2 text-[13px] md:text-body text-text-primary">
          {error}
        </p>
      )}
    </Dialog>
  );
}
