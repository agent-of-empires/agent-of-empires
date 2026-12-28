import { useState, useRef, useEffect } from "react";
import { flushSync } from "react-dom";
import { login, loginStatus, loginWithPasskey, passkeysSupported } from "../lib/api";
import { StrokeIcon } from "./icons";
import { LOCK_INPUT, LockScreen } from "./LockScreen";

interface Props {
  onSuccess: () => void;
  onUseCode: () => void;
}

export function LoginPage({ onSuccess, onUseCode }: Props) {
  const [passphrase, setPassphrase] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [showPassphrase, setShowPassphrase] = useState(false);
  const [passkeyAvailable, setPasskeyAvailable] = useState(false);
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    inputRef.current?.focus();
  }, []);

  useEffect(() => {
    if (!passkeysSupported()) return;
    let live = true;
    void loginStatus().then((s) => live && setPasskeyAvailable(s.passkey_available === true));
    return () => {
      live = false;
    };
  }, []);

  const handlePasskey = async () => {
    if (loading) return;
    setLoading(true);
    setError(null);
    const result = await loginWithPasskey();
    if (result.ok) {
      onSuccess();
      return;
    }
    setLoading(false);
    if (!result.cancelled) setError(result.error ?? "Passkey sign-in failed");
  };

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (loading || !passphrase.trim()) return;

    setLoading(true);
    setError(null);

    const result = await login(passphrase);

    if (result.ok) {
      onSuccess();
    } else {
      setError(result.error ?? "Login failed");
      // The box can't take focus until it is enabled again.
      flushSync(() => setLoading(false));
      inputRef.current?.focus();
    }
  };

  return (
    <LockScreen
      htmlFor="passphrase"
      label="Passphrase"
      field={
        <div className="relative">
          <input
            ref={inputRef}
            id="passphrase"
            type={showPassphrase ? "text" : "password"}
            value={passphrase}
            onChange={(e) => setPassphrase(e.target.value)}
            disabled={loading}
            autoComplete="current-password"
            className={`${LOCK_INPUT} pr-10`}
            placeholder="Enter passphrase"
          />
          <button
            type="button"
            onClick={() => setShowPassphrase((s) => !s)}
            className="absolute right-2 top-1/2 -translate-y-1/2 w-7 h-7 flex items-center justify-center text-text-dim hover:text-text-secondary transition-colors cursor-pointer rounded"
            tabIndex={-1}
            aria-label={showPassphrase ? "Hide passphrase" : "Show passphrase"}
          >
            {showPassphrase ? (
              <StrokeIcon size={16} strokeWidth="1.5">
                <path d="M17.94 17.94A10.07 10.07 0 0 1 12 20c-7 0-11-8-11-8a18.45 18.45 0 0 1 5.06-5.94" />
                <path d="M9.9 4.24A9.12 9.12 0 0 1 12 4c7 0 11 8 11 8a18.5 18.5 0 0 1-2.16 3.19" />
                <line x1="1" y1="1" x2="23" y2="23" />
                <path d="M14.12 14.12a3 3 0 1 1-4.24-4.24" />
              </StrokeIcon>
            ) : (
              <StrokeIcon size={16} strokeWidth="1.5">
                <path d="M1 12s4-8 11-8 11 8 11 8-4 8-11 8-11-8-11-8z" />
                <circle cx="12" cy="12" r="3" />
              </StrokeIcon>
            )}
          </button>
        </div>
      }
      error={error}
      loading={loading}
      canSubmit={!!passphrase.trim()}
      submitLabel="Sign in"
      loadingLabel="Signing in..."
      onSubmit={handleSubmit}
    >
      {passkeyAvailable && (
        <button
          type="button"
          onClick={handlePasskey}
          disabled={loading}
          className="mt-3 w-full phone-landscape:order-2 py-2.5 border border-surface-700/60 hover:bg-surface-700/30 text-text-primary text-sm font-medium rounded-lg transition-colors disabled:opacity-50 disabled:cursor-not-allowed cursor-pointer"
        >
          Sign in with passkey
        </button>
      )}
      <button
        type="button"
        onClick={onUseCode}
        disabled={loading}
        className="mt-3 w-full min-h-8 pointer-coarse:min-h-11 phone-landscape:order-2 text-text-secondary hover:text-text-primary text-sm transition-colors cursor-pointer disabled:opacity-50 disabled:cursor-not-allowed"
      >
        Use a code from another device
      </button>
    </LockScreen>
  );
}
