import { useRef } from "react";
import { useFocusTrap } from "../../hooks/useFocusTrap";
import { CloseButton, Dialog, Spinner } from "../Dialog";

/** Holds focus in a modal while the wizard chunk loads, so Tab never reaches the dashboard behind it. */
export function WizardLoading({ onClose }: { onClose: () => void }) {
  const dialogRef = useRef<HTMLDivElement>(null);
  // Focus stays on the opener: the wizard records it as its own opener when it replaces this.
  useFocusTrap(() => dialogRef.current);
  return (
    <Dialog
      id="wizard-loading"
      rootRef={dialogRef}
      describedBy={false}
      title="New session"
      onDismiss={onClose}
      headerEnd={<CloseButton onClick={onClose} />}
    >
      <div className="flex items-center gap-2 text-xs font-mono uppercase tracking-wide text-text-dim" aria-busy="true">
        <Spinner />
        Loading wizard…
      </div>
    </Dialog>
  );
}
