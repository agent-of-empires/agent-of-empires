import { useState, useRef, useEffect } from "react";
import { flushSync } from "react-dom";
import { saveToken } from "../lib/token";
import { resetTokenExpired } from "../lib/fetchInterceptor";
import { verifyToken } from "../lib/api";
import { DEVICE_CODE_HINT, isMistypedCode, parseDeviceCode } from "../lib/deviceCode";
import { LOCK_INPUT, LockScreen } from "./LockScreen";

interface Props {
  onSuccess: () => void;
  /** A one-time code from another device was entered instead of a token. */
  onCode: (code: string) => void;
}

/** Extract a token from user input. Accepts either a raw 64-char hex token
 *  or a full dashboard URL containing `?token=<value>`. */
function extractToken(input: string): string {
  const trimmed = input.trim();
  try {
    const url = new URL(trimmed);
    const param = url.searchParams.get("token");
    if (param) return param;
  } catch {
    // Not a URL, treat as raw token
  }
  return trimmed;
}

export function TokenEntryPage({ onSuccess, onCode }: Props) {
  const [value, setValue] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    inputRef.current?.focus();
  }, []);

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    const code = parseDeviceCode(value);
    if (code) return onCode(code);
    const token = extractToken(value);
    if (loading || !token) return;
    if (isMistypedCode(value)) return setError(DEVICE_CODE_HINT);

    setLoading(true);
    setError(null);

    // Save to localStorage so the fetch interceptor attaches it as Bearer
    saveToken(token);
    resetTokenExpired();

    // /api/login/status is exempt from the passphrase session check, so a token-good-but-passphrase-missing paste
    // verifies as success here and App.tsx routes to LoginPage.
    const verified = await verifyToken();

    if (verified) {
      onSuccess();
    } else {
      // The interceptor already cleared localStorage on 401. Reset the
      // dedup flags so the next submission attempt can be detected too.
      resetTokenExpired();
      setError("Invalid token. Copy the token from your `aoe serve` output and try again.");
      // The box can't take focus until it is enabled again.
      flushSync(() => setLoading(false));
      inputRef.current?.focus();
    }
  };

  return (
    <LockScreen
      note={
        <>
          Your session token has expired or is missing. Paste the dashboard URL or token from{" "}
          <code className="text-brand-500 font-mono">aoe serve</code> to reconnect. Or type a code: on a device that is
          signed in, open the menu at the top right and choose Add a device.
        </>
      }
      htmlFor="token"
      label="Code, token or URL"
      field={
        <input
          ref={inputRef}
          id="token"
          type="text"
          value={value}
          onChange={(e) => setValue(e.target.value)}
          disabled={loading}
          autoComplete="off"
          spellCheck={false}
          className={`${LOCK_INPUT} font-mono`}
          placeholder="Code, token or URL"
        />
      }
      error={error}
      loading={loading}
      canSubmit={!!value.trim()}
      submitLabel="Connect"
      loadingLabel="Connecting..."
      onSubmit={handleSubmit}
    />
  );
}
