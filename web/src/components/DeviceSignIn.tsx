// The new device's side of a one-time code: use it, show the number, and wait for Allow on the other device.

import { useEffect, useRef, useState, type FormEvent } from "react";
import { flushSync } from "react-dom";
import { claimDeviceCode, collectDeviceSignIn } from "../lib/api";
import { DEVICE_CODE_HINT, parseDeviceCode } from "../lib/deviceCode";
import { BUTTON_SECONDARY } from "../lib/surfaces";
import { Spinner } from "./Dialog";
import { LOCK_INPUT, LockScreen } from "./LockScreen";

const POLL_MS = 1500;

interface Props {
  /** A code that was scanned, or typed on another sign-in screen. Null asks for one. */
  code: string | null;
  onSuccess: () => void;
  onCancel: () => void;
}

export function DeviceSignIn({ code: given, onSuccess, onCancel }: Props) {
  const [code, setCode] = useState(given);
  if (code) return <WaitForAllow code={code} onSuccess={onSuccess} onBack={() => setCode(null)} onCancel={onCancel} />;
  return <CodeEntry onCode={setCode} onCancel={onCancel} />;
}

function CodeEntry({ onCode, onCancel }: { onCode: (code: string) => void; onCancel: () => void }) {
  const [value, setValue] = useState("");
  const [error, setError] = useState<string | null>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  useEffect(() => inputRef.current?.focus(), []);

  const submit = (e: FormEvent) => {
    e.preventDefault();
    const code = parseDeviceCode(value);
    if (code) onCode(code);
    else setError(DEVICE_CODE_HINT);
  };

  return (
    <LockScreen
      note="On a device that is signed in, open the menu at the top right and choose Add a device."
      htmlFor="device-code"
      label="Code"
      field={
        <input
          ref={inputRef}
          id="device-code"
          type="text"
          value={value}
          onChange={(e) => setValue(e.target.value)}
          autoComplete="off"
          autoCapitalize="characters"
          spellCheck={false}
          className={`${LOCK_INPUT} font-mono uppercase`}
        />
      }
      error={error}
      loading={false}
      canSubmit={!!value.trim()}
      submitLabel="Continue"
      loadingLabel=""
      onSubmit={submit}
    >
      <button type="button" onClick={onCancel} className={`${BUTTON_SECONDARY} mt-3 w-full phone-landscape:order-2`}>
        Back
      </button>
    </LockScreen>
  );
}

function WaitForAllow({
  code,
  onSuccess,
  onBack,
  onCancel,
}: {
  code: string;
  onSuccess: () => void;
  onBack: () => void;
  onCancel: () => void;
}) {
  const [number, setNumber] = useState<number | null>(null);
  const [finishing, setFinishing] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const cardRef = useRef<HTMLDivElement>(null);
  const backRef = useRef<HTMLButtonElement>(null);
  useEffect(() => (error ? backRef : cardRef).current?.focus(), [error, finishing]);
  const done = useRef(onSuccess);
  useEffect(() => {
    done.current = onSuccess;
  });

  useEffect(() => {
    let live = true;
    let timer: ReturnType<typeof setTimeout>;
    const ask = async (finish: boolean) => {
      const answer = await collectDeviceSignIn(code, finish);
      if (!live) return;
      if (answer.ok && finish) done.current();
      else if (answer.ok) {
        // Back has to be gone first: the login this brings is for every tab, so it can't be taken back.
        flushSync(() => setFinishing(true));
        void ask(true);
      } else if (answer.waiting) timer = setTimeout(() => void ask(finish), POLL_MS);
      else setError(answer.error ?? "The sign-in ended");
    };
    void claimDeviceCode(code).then((claimed) => {
      if (!live) return;
      if (!claimed.ok) return setError(claimed.error);
      setNumber(claimed.number);
      timer = setTimeout(() => void ask(false), POLL_MS);
    });
    return () => {
      live = false;
      clearTimeout(timer);
    };
  }, [code]);

  return (
    <div className="h-(--app-height) flex items-center justify-center bg-surface-900 p-4 safe-area-inset">
      <div
        ref={cardRef}
        tabIndex={-1}
        aria-live="polite"
        className="outline-none w-full max-w-sm animate-slide-up bg-surface-800 border border-surface-700/40 rounded-xl p-8 text-center text-[15px] md:text-body text-text-primary phone-landscape:p-4"
      >
        {error ? (
          <>
            <h1 className="text-lg font-semibold">Not signed in</h1>
            <p className="mt-3">{error}</p>
            <button ref={backRef} type="button" onClick={onCancel} className={`${BUTTON_SECONDARY} mt-6 w-full`}>
              Back
            </button>
          </>
        ) : finishing ? (
          <p className="flex items-center justify-center gap-2">
            <Spinner /> Signing in…
          </p>
        ) : number === null ? (
          <p className="flex items-center justify-center gap-2">
            <Spinner /> Checking the code…
          </p>
        ) : (
          <>
            <h1 className="text-lg font-semibold">Almost there</h1>
            <p className="my-6 text-[56px] leading-none tabular-nums phone-landscape:my-3" data-testid="device-number">
              {number}
            </p>
            <p>
              On the device that showed the code, check that it says {number} and choose <strong>Allow</strong>.
            </p>
            <p className="mt-6 flex items-center justify-center gap-2 text-text-secondary phone-landscape:mt-3">
              <Spinner /> Waiting for Allow…
            </p>
          </>
        )}
        {/* One button for both steps, so it keeps the focus when the number arrives. */}
        {!error && !finishing && (
          <button type="button" onClick={onBack} className={`${BUTTON_SECONDARY} mt-6 w-full phone-landscape:mt-3`}>
            Back
          </button>
        )}
      </div>
    </div>
  );
}
