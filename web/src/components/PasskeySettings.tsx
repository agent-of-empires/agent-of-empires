import { useCallback, useEffect, useState } from "react";
import { CAPTION } from "../lib/surfaces";
import { PASSKEYS_ROW } from "./settings/settingsSearchRows";

import { fetchPasskeys, passkeysSupported, registerPasskey, removePasskey, type PasskeyInfo } from "../lib/api";

export function PasskeySettings() {
  const [passkeys, setPasskeys] = useState<PasskeyInfo[] | null>(null);
  const [loadFailed, setLoadFailed] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [label, setLabel] = useState(() => navigator.platform || "This device");

  const load = useCallback(async () => {
    const list = await fetchPasskeys();
    if (list) setPasskeys(list);
    setLoadFailed(list === null);
  }, []);

  useEffect(() => {
    // Deferred so the state update is not synchronous in the effect body.
    const first = setTimeout(load, 0);
    return () => clearTimeout(first);
  }, [load]);

  const canAdd = passkeysSupported();
  // Hidden only when this browser can't add one and there are none. While loading, a browser that can shows the
  // heading, so a search jump to Passkeys has its anchor from the start.
  if (!loadFailed && !canAdd && (passkeys === null || passkeys.length === 0)) return null;

  const onAdd = async () => {
    setBusy(true);
    setError(null);
    const result = await registerPasskey(label);
    setBusy(false);
    if (result.ok) await load();
    else if (!result.cancelled) setError(result.error ?? "Could not add passkey");
  };

  const onRemove = async (id: string) => {
    setBusy(true);
    setError(null);
    const ok = await removePasskey(id);
    setBusy(false);
    if (ok) await load();
    else setError("Could not remove passkey");
  };

  return (
    <div className="mt-8">
      <h3 className={CAPTION} data-settings-anchor={PASSKEYS_ROW.id}>
        {PASSKEYS_ROW.label}
      </h3>
      {loadFailed && (
        <div className="flex items-center gap-3 mb-3">
          <p className="font-body text-[13px] md:text-body text-status-error">Could not load passkeys</p>
          <button
            type="button"
            onClick={load}
            className="text-[13px] md:text-body font-medium text-text-secondary border border-surface-700 rounded-lg px-2 py-1 hover:bg-surface-700/30"
          >
            Retry
          </button>
        </div>
      )}
      {passkeys === null && !loadFailed && (
        <p className="font-mono text-[11px] md:text-meta text-text-muted">Loading...</p>
      )}
      {passkeys?.map((p) => (
        <div key={p.credential_id} className="flex items-center justify-between gap-3 py-3 border-b border-surface-700">
          <div className="min-w-0">
            <p className="font-body text-[13px] md:text-body font-medium text-text-primary">{p.label}</p>
            <p className="font-body text-[11px] md:text-meta text-text-secondary">{p.origin}</p>
            <p className="font-body text-[11px] md:text-meta text-text-muted">
              {p.last_used_at_ms ? `last used ${new Date(p.last_used_at_ms).toLocaleString()}` : "never used"}
            </p>
          </div>
          <button
            type="button"
            onClick={() => onRemove(p.credential_id)}
            disabled={busy}
            className="shrink-0 text-[13px] md:text-body font-medium text-status-error border border-status-error/40 rounded px-2 py-1 hover:bg-status-error/10 disabled:opacity-50"
          >
            Remove
          </button>
        </div>
      ))}
      {error && <p className="font-body text-[13px] md:text-body text-status-error mt-2">{error}</p>}
      {canAdd && (passkeys !== null || loadFailed) && (
        <div className="mt-4 flex items-center gap-2">
          <input
            type="text"
            value={label}
            onChange={(e) => setLabel(e.target.value)}
            maxLength={64}
            aria-label="Passkey label"
            className="min-w-0 flex-1 px-2 py-1.5 bg-surface-900 border border-surface-700/60 rounded text-text-primary text-[13px] md:text-body focus:outline-none focus:ring-2 focus:ring-brand-600"
          />
          <button
            type="button"
            onClick={onAdd}
            disabled={busy}
            className="shrink-0 text-[13px] md:text-body font-medium text-text-secondary border border-surface-700 rounded-lg px-3 py-1.5 hover:bg-surface-700/30 disabled:opacity-50"
          >
            {busy ? "Waiting..." : "Add a passkey for this device"}
          </button>
        </div>
      )}
    </div>
  );
}
