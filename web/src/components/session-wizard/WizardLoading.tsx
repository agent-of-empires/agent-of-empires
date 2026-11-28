import { useEffect, useRef } from "react";
import { useFocusTrap } from "../../hooks/useFocusTrap";
import { CloseButton, Dialog, Spinner } from "../Dialog";

/** Holds focus in a modal while the wizard chunk loads, so Tab never reaches the dashboard behind it. */
export function WizardLoading({ onClose }: { onClose: () => void }) {
  const dialogRef = useRef<HTMLDivElement>(null);
  const closeRef = useRef<HTMLButtonElement>(null);
  useEffect(() => closeRef.current?.focus(), []);
  useFocusTrap(() => dialogRef.current, { restoreFocus: true });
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
