import { useEffect, useRef } from "react";
import { useFocusTrap } from "../../hooks/useFocusTrap";
import { BUTTON_INLINE } from "../../lib/surfaces";
import { CloseButton, Dialog, Spinner } from "../Dialog";

/**
 * Holds focus in a modal while the wizard chunk loads, or offers Reload and Close when it failed to load.
 * `opener` is what the wizard will restore to as well.
 */
export function WizardLoading({
  onClose,
  opener,
  failed = false,
}: {
  onClose: () => void;
  opener: HTMLElement | null;
  failed?: boolean;
}) {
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
      {failed ? (
        <div className="flex items-center justify-between gap-3 text-xs font-mono uppercase tracking-wide text-text-dim">
          Couldn't load the wizard.
          <button type="button" onClick={() => window.location.reload()} className={BUTTON_INLINE}>
            Reload
          </button>
        </div>
      ) : (
        <div
          className="flex items-center gap-2 text-xs font-mono uppercase tracking-wide text-text-dim"
          aria-busy="true"
        >
          <Spinner />
          Loading wizard…
        </div>
      )}
    </Dialog>
  );
}
