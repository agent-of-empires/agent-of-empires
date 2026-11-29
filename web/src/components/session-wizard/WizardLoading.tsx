import { useRef, useState } from "react";
import { useFocusTrap } from "../../hooks/useFocusTrap";
import { CloseButton, Dialog, Spinner } from "../Dialog";

/** Holds focus in a modal while the wizard chunk loads, so Tab never reaches the dashboard behind it. */
export function WizardLoading({ onClose }: { onClose: () => void }) {
  const dialogRef = useRef<HTMLDivElement>(null);
  // Focus stays on the opener while loading: the wizard records it as its own opener when it replaces this.
  // Only a cancel hands it back, since the unmounting Close button would otherwise drop it.
  const [opener] = useState(() => document.activeElement as HTMLElement | null);
  const cancel = () => {
    onClose();
    opener?.focus();
  };
  useFocusTrap(() => dialogRef.current);
  return (
    <Dialog
      id="wizard-loading"
      rootRef={dialogRef}
      describedBy={false}
      title="New session"
      onDismiss={cancel}
      headerEnd={<CloseButton onClick={cancel} />}
    >
      <div className="flex items-center gap-2 text-xs font-mono uppercase tracking-wide text-text-dim" aria-busy="true">
        <Spinner />
        Loading wizard…
      </div>
    </Dialog>
  );
}
