import { useEffect, useRef } from "react";
import { useFocusTrap } from "../../hooks/useFocusTrap";
import { CloseButton, Dialog, Spinner } from "../Dialog";

/** Holds focus in a modal while the wizard chunk loads; `opener` is what the wizard will restore to as well. */
export function WizardLoading({ onClose, opener }: { onClose: () => void; opener: HTMLElement | null }) {
  const dialogRef = useRef<HTMLDivElement>(null);
  const closeRef = useRef<HTMLButtonElement>(null);
  useEffect(() => closeRef.current?.focus(), []);
  useFocusTrap(() => dialogRef.current, { restoreFocus: true, opener });
  return (
    <Dialog
      id="wizard-loading"
      rootRef={dialogRef}
      describedBy={false}
      title="New session"
      onDismiss={onClose}
      headerEnd={<CloseButton buttonRef={closeRef} onClick={onClose} />}
    >
      <div className="flex items-center gap-2 text-xs font-mono uppercase tracking-wide text-text-dim" aria-busy="true">
        <Spinner />
        Loading wizard…
      </div>
    </Dialog>
  );
}
