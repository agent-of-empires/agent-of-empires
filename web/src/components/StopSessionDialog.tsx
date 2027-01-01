import { useCallback, useRef, type ReactNode } from "react";
import { CancelButton, ConfirmButton, Dialog } from "./Dialog";
import { useBusyAction, useConfirmKeys, useDialogFocus } from "./dialogHooks";

interface Props {
  sessionTitle: string;
  onConfirm: () => Promise<void>;
  onCancel: () => void;
}

export function StopSessionDialog({ sessionTitle, onConfirm, onCancel }: Props) {
  return (
    <SessionConfirmDialog
      id="stop-session-dialog"
      title="Stop Session"
      confirmLabel="Stop"
      busyLabel="Stopping..."
      onConfirm={onConfirm}
      onCancel={onCancel}
    >
      Are you sure you want to stop <span className="font-mono text-text-primary">{sessionTitle}</span>? The agent
      stops, but the session is kept and can be resumed later.
    </SessionConfirmDialog>
  );
}

export function RestartSessionDialog({
  sessionTitle,
  waiting,
  queued,
  onConfirm,
  onCancel,
}: {
  sessionTitle: string;
  waiting: boolean;
  queued: boolean;
  onConfirm: () => void;
  onCancel: () => void;
}) {
  const confirm = useCallback(async () => onConfirm(), [onConfirm]);
  return (
    <SessionConfirmDialog
      id="restart-session-dialog"
      title="Restart Session"
      confirmLabel="Restart"
      busyLabel="Restarting..."
      answersEscape
      onConfirm={confirm}
      onCancel={onCancel}
    >
      <span className="font-mono text-text-primary">{sessionTitle.trim() || "This Session"}</span>{" "}
      {waiting ? "is waiting for your answer." : "is working."} Restarting stops its current turn.
      {queued && " Queued messages are sent once the agent is ready."}
    </SessionConfirmDialog>
  );
}

function SessionConfirmDialog({
  id,
  title,
  confirmLabel,
  busyLabel,
  answersEscape,
  onConfirm,
  onCancel,
  children,
}: {
  id: string;
  title: string;
  confirmLabel: string;
  busyLabel: string;
  answersEscape?: boolean;
  onConfirm: () => Promise<void>;
  onCancel: () => void;
  children: ReactNode;
}) {
  const [busy, handleConfirm] = useBusyAction(onConfirm);
  const confirmButtonRef = useRef<HTMLButtonElement | null>(null);
  useDialogFocus(confirmButtonRef);
  useConfirmKeys(onCancel, handleConfirm, busy);

  return (
    <Dialog
      id={id}
      title={title}
      onDismiss={onCancel}
      answersEscape={answersEscape}
      footer={
        <>
          <CancelButton onClick={onCancel} disabled={busy} />
          <ConfirmButton buttonRef={confirmButtonRef} onClick={handleConfirm} busy={busy}>
            {busy ? busyLabel : confirmLabel}
          </ConfirmButton>
        </>
      }
    >
      <p className="text-[13px] md:text-body text-text-secondary">{children}</p>
    </Dialog>
  );
}
