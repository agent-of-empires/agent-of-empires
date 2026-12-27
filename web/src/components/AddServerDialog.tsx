import { useId, useRef, useState, type FormEvent, type RefObject } from "react";
import { createPortal } from "react-dom";

import { useFocusTrap } from "../hooks/useFocusTrap";
import { addressProblem, typedAddress, type SavedServer } from "../lib/servers";
import { FIELD_LABEL, INPUT } from "../lib/surfaces";
import { CancelButton, ConfirmButton, Dialog } from "./Dialog";
import { useDialogFocus } from "./dialogHooks";

/** Asks for a server's name and address. `own` names the server this page is from instead. */
export function AddServerDialog({
  servers,
  own = false,
  onAdd,
  onClose,
  returnFocusTo,
}: {
  servers: SavedServer[];
  own?: boolean;
  /** Resolves false when nothing was saved, as when the passphrase is asked first. */
  onAdd: (server: SavedServer) => Promise<boolean>;
  onClose: () => void;
  returnFocusTo: RefObject<HTMLElement | null>;
}) {
  const [name, setName] = useState("");
  const [address, setAddress] = useState(own ? window.location.origin : "");
  const [problem, setProblem] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const rootRef = useRef<HTMLDivElement>(null);
  const nameRef = useRef<HTMLInputElement>(null);
  const id = useId();
  const title = own ? "Name this server" : "Add server";
  useDialogFocus(nameRef, false, returnFocusTo);
  useFocusTrap(() => rootRef.current);

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    if (busy) return;
    const origin = typedAddress(address);
    const refused = origin
      ? addressProblem(origin, servers, window.location.origin)
      : "Type the address you open its dashboard at, such as https://work.example.com.";
    setProblem(refused);
    if (!origin || refused) return;
    setBusy(true);
    const saved = await onAdd({ name: name.trim(), address: origin });
    setBusy(false);
    if (saved) onClose();
    else setProblem(`Not saved. If AoE asked for your passphrase, press ${title} again.`);
  };

  // On the body: the phone's session list lies under the page, which would cover the dialog.
  return createPortal(
    <div
      onKeyDown={(e) => {
        if (e.key !== "Escape") return;
        e.preventDefault();
        if (!busy) onClose();
      }}
    >
      <Dialog
        id="add-server"
        title={title}
        rootRef={rootRef}
        describedBy={`${id}-note`}
        noBareShortcuts
        answersEscape
        onDismiss={busy ? undefined : onClose}
        dismissOn="mousedown"
        footer={
          <>
            <CancelButton onClick={onClose} disabled={busy} />
            <ConfirmButton type="submit" form={`${id}-form`} busy={busy} disabled={!name.trim() || !address.trim()}>
              {title}
            </ConfirmButton>
          </>
        }
      >
        <form id={`${id}-form`} onSubmit={(e) => void submit(e)} className="space-y-4">
          <div>
            <label htmlFor={`${id}-name`} className={FIELD_LABEL}>
              Name
            </label>
            <input
              id={`${id}-name`}
              ref={nameRef}
              className={INPUT}
              value={name}
              placeholder={own ? "Personal" : "Work"}
              onChange={(e) => setName(e.target.value)}
            />
          </div>
          {!own && (
            <div>
              <label htmlFor={`${id}-address`} className={FIELD_LABEL}>
                Address
              </label>
              <input
                id={`${id}-address`}
                className={INPUT}
                value={address}
                placeholder="https://work.example.com"
                inputMode="url"
                autoCapitalize="off"
                autoCorrect="off"
                spellCheck={false}
                aria-invalid={problem ? true : undefined}
                onChange={(e) => {
                  setAddress(e.target.value);
                  setProblem(null);
                }}
              />
            </div>
          )}
          {problem && (
            <p role="alert" className="text-[13px] md:text-meta text-status-error">
              {problem}
            </p>
          )}
          <p id={`${id}-note`} className="text-[13px] md:text-meta text-text-secondary">
            Saves the name and address only.{own ? "" : " You sign in on that server's own page."}
          </p>
        </form>
      </Dialog>
    </div>,
    document.body,
  );
}
