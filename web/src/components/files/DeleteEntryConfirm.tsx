import { useCallback, useRef } from "react";
import { CancelButton, ConfirmButton, Dialog } from "../Dialog";
import { useConfirmKeys, useDialogFocus } from "../dialogHooks";

export function DeleteEntryConfirm({
  path,
  folder,
  unsaved,
  onConfirm,
  onCancel,
}: {
  path: string;
  folder: boolean;
  /** Unsaved edits to the file, or to files in the folder, are lost with it. */
  unsaved: boolean;
  onConfirm: () => void;
  onCancel: () => void;
}) {
  const confirmButtonRef = useRef<HTMLButtonElement | null>(null);
  // A ref, not state, so an Enter+click double fire is blocked before a re-render.
  const firedRef = useRef(false);
  const confirm = useCallback(() => {
    if (firedRef.current) return;
    firedRef.current = true;
    onConfirm();
  }, [onConfirm]);
  useDialogFocus(confirmButtonRef);
  useConfirmKeys(onCancel, confirm);

  return (
    <Dialog
      id="delete-entry-dialog"
      answersEscape
      title={folder ? "Delete folder" : "Delete file"}
      titleClassName="text-status-error"
      onDismiss={onCancel}
      footer={
        <>
          <CancelButton onClick={onCancel} />
          <ConfirmButton buttonRef={confirmButtonRef} onClick={confirm} testId="delete-entry-confirm" tone="danger">
            Delete
          </ConfirmButton>
        </>
      }
    >
      <p className="text-[13px] md:text-body text-text-secondary">
        Permanently delete <span className="font-mono break-all text-text-primary">{path}</span>
        {folder ? " and everything in it" : ""}? This cannot be undone.
        {unsaved && " Unsaved changes to its files are discarded too."}
      </p>
    </Dialog>
  );
}
