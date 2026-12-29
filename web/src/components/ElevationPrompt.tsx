// Inline passphrase prompt that pops when a sensitive request returns `403 elevation_required` (terminal attach,
// structured view command exec, approval resolution, file writes).

import { useEffect, useRef, useState } from "react";

import { elevateLogin } from "../lib/api";
import { ELEVATION_CONFIRMED_EVENT, ELEVATION_REQUIRED_EVENT } from "../lib/fetchInterceptor";
import { INPUT } from "../lib/surfaces";
import { CancelButton, ConfirmButton, Dialog } from "./Dialog";

export function ElevationPrompt() {
  const [open, setOpen] = useState(false);
  const [passphrase, setPassphrase] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    const onElevationRequired = () => {
      setOpen(true);
      setPassphrase("");
      setError(null);
      setLoading(false);
    };
    window.addEventListener(ELEVATION_REQUIRED_EVENT, onElevationRequired);
    return () => window.removeEventListener(ELEVATION_REQUIRED_EVENT, onElevationRequired);
  }, []);

  const close = () => setOpen(false);

  const handleSubmit = async (event: React.FormEvent) => {
    event.preventDefault();
    if (loading || !passphrase.trim()) return;
    setLoading(true);
    setError(null);
    const result = await elevateLogin(passphrase);
    if (result.ok) {
      setLoading(false);
      setOpen(false);
      window.dispatchEvent(new Event(ELEVATION_CONFIRMED_EVENT));
      return;
    }
    setError(result.error ?? "Could not confirm passphrase");
    setLoading(false);
    inputRef.current?.focus();
  };

  if (!open) return null;

  return (
    <Dialog
      id="elevation-prompt"
      // Over the sandbox Log in dialog, which can ask for it.
      layer="z-[70]"
      title="Confirm passphrase"
      panelClassName="md:w-[384px]"
      describedBy="elevation-prompt-note"
      onDismiss={close}
      footer={
        <>
          <CancelButton onClick={close} disabled={loading} />
          <ConfirmButton type="submit" form="elevation-prompt-form" disabled={loading || !passphrase.trim()}>
            {loading ? "Confirming..." : "Confirm"}
          </ConfirmButton>
        </>
      }
    >
      <form id="elevation-prompt-form" onSubmit={handleSubmit} className="flex flex-col">
        <p
          id="elevation-prompt-note"
          className="mb-3 phone-landscape:order-last phone-landscape:mt-3 phone-landscape:mb-0 text-[13px] md:text-xs text-text-muted"
        >
          This action requires re-entering your passphrase. The confirmation stays valid for 15 minutes; you will not be
          prompted again during that window.
        </p>
        <input
          ref={inputRef}
          autoFocus
          type="password"
          autoComplete="current-password"
          value={passphrase}
          onChange={(e) => setPassphrase(e.target.value)}
          disabled={loading}
          placeholder="Enter passphrase"
          aria-label="Passphrase"
          className={`${INPUT} pointer-coarse:text-[16px]`}
        />
        {error && <p className="mt-3 phone-landscape:mt-1 text-[13px] md:text-xs text-status-error">{error}</p>}
      </form>
    </Dialog>
  );
}
