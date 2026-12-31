import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import { useFocusTrap } from "../../hooks/useFocusTrap";
import { CancelButton, ConfirmButton, Dialog } from "../Dialog";
import { useAnswerDelay } from "../dialogHooks";

interface Props {
  /** Prefix for the `-dialog` and `-proceed` test ids. */
  id: string;
  title: string;
  confirmLabel: string;
  /** Shown on the confirm button while the request runs; defaults to the create's wording. */
  busyLabel?: string;
  /** Defaults to Cancel. */
  cancelLabel?: string;
  /** Shown on the cancel button of a `deliberate` dialog while its answer is sent. */
  cancelBusyLabel?: string;
  /**
   * For a dialog whose answers are both remembered: the cancel button holds focus, Escape answers with it,
   * only the confirm button itself confirms, and answers right after opening are ignored.
   */
  deliberate?: boolean;
  /** `danger` for a confirm that removes something. */
  tone?: "brand" | "danger";
  layer?: string;
  /** Returning false resets the confirm button while the dialog stays open. */
  onConfirm: () => Promise<boolean | void> | boolean | void;
  onCancel: () => void;
  children: ReactNode;
}

/** Shared modal shell for confirmations that pause a session create. */
export function ConfirmCreateDialog({
  id,
  title,
  confirmLabel,
  busyLabel = "Creating...",
  cancelLabel,
  cancelBusyLabel = cancelLabel,
  deliberate = false,
  tone,
  layer,
  onConfirm,
  onCancel,
  children,
}: Props) {
  const [confirming, setConfirming] = useState(false);
  const [cancelling, setCancelling] = useState(false);
  const busy = confirming || cancelling;
  const answerReady = useAnswerDelay();
  const initialFocusRef = useRef<HTMLButtonElement | null>(null);
  const previousFocusRef = useRef<HTMLElement | null>(null);
  const dialogRef = useRef<HTMLDivElement | null>(null);
  // Without its own trap, Tab leaves for the wizard behind it, whose trap then pulls focus in.
  useFocusTrap(() => dialogRef.current);

  const handleCancel = useCallback(() => {
    if (!deliberate) return onCancel();
    if (busy || !answerReady()) return;
    setCancelling(true);
    // Both buttons are disabled now, and a disabled button loses focus.
    dialogRef.current?.focus();
    onCancel();
  }, [deliberate, busy, answerReady, onCancel]);

  const handleConfirm = useCallback(async () => {
    if (deliberate && !answerReady()) return;
    setConfirming(true);
    dialogRef.current?.focus();
    try {
      const keepOpen = await onConfirm();
      if (keepOpen === false) setConfirming(false);
    } catch {
      setConfirming(false);
    }
  }, [deliberate, answerReady, onConfirm]);

  useEffect(() => {
    previousFocusRef.current = document.activeElement as HTMLElement | null;
    initialFocusRef.current?.focus();
    return () => {
      previousFocusRef.current?.focus?.();
    };
  }, []);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      // A held key repeats, which would also click the focused button.
      if (deliberate && e.repeat && (e.key === "Enter" || e.key === "Escape")) return e.preventDefault();
      if (e.key === "Escape") {
        // A passphrase prompt above this dialog owns Escape until it closes.
        if (document.querySelector('[data-testid="elevation-prompt"]')) return;
        handleCancel();
        return;
      }
      if (e.key === "Enter" && !deliberate) {
        const tag = (e.target as HTMLElement | null)?.tagName;
        if (tag === "INPUT" || tag === "TEXTAREA" || tag === "BUTTON") return;
        if (confirming) return;
        e.preventDefault();
        void handleConfirm();
      }
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, [handleCancel, handleConfirm, confirming, deliberate]);

  return (
    <Dialog
      id={`${id}-dialog`}
      layer={layer}
      title={title}
      titleClassName="text-status-warning-text"
      rootRef={dialogRef}
      rootTabIndex={-1}
      noBareShortcuts
      answersEscape={deliberate}
      bodyClassName="space-y-3"
      onDismiss={handleCancel}
      footer={
        <>
          <CancelButton
            buttonRef={deliberate ? initialFocusRef : undefined}
            onClick={handleCancel}
            disabled={busy}
            label={cancelling ? cancelBusyLabel : cancelLabel}
          />
          <ConfirmButton
            buttonRef={deliberate ? undefined : initialFocusRef}
            onClick={handleConfirm}
            busy={confirming}
            disabled={cancelling}
            testId={`${id}-proceed`}
            tone={tone}
          >
            {confirming ? busyLabel : confirmLabel}
          </ConfirmButton>
        </>
      }
    >
      {children}
    </Dialog>
  );
}
