import { useEffect, useRef } from "react";
import { useFocusTrap } from "../hooks/useFocusTrap";
import { reloadDocument } from "../lib/sessionRoute";
import { BUTTON_INLINE } from "../lib/surfaces";
import { CloseButton, Dialog, Spinner } from "./Dialog";

/**
 * Holds focus in a modal while a lazy dialog's chunk loads, or offers Reload and Close when it failed to load.
 * `opener` is what the dialog will restore to as well.
 */
export function DialogLoading({
  id,
  title,
  noun,
  onClose,
  opener,
  failed = false,
}: {
  id: string;
  title: string;
  /** Names the dialog in the status text, such as "wizard". */
  noun: string;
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
      id={id}
      rootRef={dialogRef}
      describedBy={false}
      title={title}
      onDismiss={onClose}
      headerEnd={<CloseButton buttonRef={closeRef} onClick={onClose} />}
    >
      {failed ? (
        <div className="flex items-center justify-between gap-3 text-meta uppercase tracking-wide text-text-secondary">
          Couldn't load the {noun}.
          <button type="button" onClick={reloadDocument} className={BUTTON_INLINE}>
            Reload
          </button>
        </div>
      ) : (
        <div className="flex items-center gap-2 text-meta uppercase tracking-wide text-text-secondary" aria-busy="true">
          <Spinner />
          Loading {noun}…
        </div>
      )}
    </Dialog>
  );
}
