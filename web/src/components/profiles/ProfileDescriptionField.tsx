import { useEffect, useId, useRef, useState, type RefObject } from "react";
import { updateProfileSettings, type SaveOutcome } from "../../lib/api";
import { FIELD_HINT, INPUT } from "../../lib/surfaces";

/** How long typing must pause before the description saves. */
export const DESCRIPTION_SAVE_DELAY_MS = 600;

type Status = { kind: "idle" | "saving" | "saved" } | { kind: "error"; outcome: Exclude<SaveOutcome, "committed"> };

interface Props {
  profile: string;
  /** The stored description, or null while it loads. */
  stored: string | null;
  readOnly?: boolean;
  /** Set to a function that sends any waiting save now; the parent awaits it before renaming, deleting or leaving. */
  flushRef: RefObject<(() => Promise<void>) | null>;
}

/** Keyed by profile, so a switch remounts it and every save names the profile it was typed for. */
export function ProfileDescriptionField({ profile, stored, readOnly, flushRef }: Props) {
  const id = useId();
  // What the user typed; until they type, the field shows the stored text, so a late load never replaces an edit.
  const [edited, setEdited] = useState<string | null>(null);
  const value = edited ?? stored ?? "";
  const [status, setStatus] = useState<Status>({ kind: "idle" });
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const waiting = useRef<string | null>(null);
  // Only the newest save may set the status.
  const seq = useRef(0);
  const mounted = useRef(true);

  const save = async (text: string) => {
    const mine = ++seq.current;
    if (mounted.current) setStatus({ kind: "saving" });
    const trimmed = text.trim();
    const outcome = await updateProfileSettings(profile, { description: trimmed ? trimmed : null });
    if (!mounted.current || mine !== seq.current) return;
    setStatus(outcome === "committed" ? { kind: "saved" } : { kind: "error", outcome });
  };

  const flush = async () => {
    if (timer.current) clearTimeout(timer.current);
    timer.current = null;
    const text = waiting.current;
    waiting.current = null;
    if (text !== null) await save(text);
  };

  useEffect(() => {
    flushRef.current = flush;
    return () => {
      if (flushRef.current === flush) flushRef.current = null;
    };
  });

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      void flush();
    };
    // flush reads refs only, so the unmount copy sends the latest waiting text.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const onChange = (text: string) => {
    setEdited(text);
    waiting.current = text;
    if (timer.current) clearTimeout(timer.current);
    timer.current = setTimeout(() => void flush(), DESCRIPTION_SAVE_DELAY_MS);
  };

  return (
    <div>
      <div className="flex items-center gap-2 mb-1">
        <label htmlFor={id} className="text-[15px] md:text-sm text-text-primary">
          Description
        </label>
        <span role="status" className="text-[13px] md:text-meta">
          {status.kind === "saving" && <span className="text-text-secondary">Saving…</span>}
          {status.kind === "saved" && (
            <span className="inline-flex items-center gap-1 text-text-secondary">
              <svg className="w-3 h-3" viewBox="0 0 16 16" aria-hidden="true">
                <path d="M3.5 8.5l3 3 6-6.5" fill="none" stroke="currentColor" strokeWidth="1.7" />
              </svg>
              Saved
            </span>
          )}
          {status.kind === "error" && (
            <span className="inline-flex items-center gap-2 text-status-error">
              {status.outcome === "uncertain" ? "Couldn't confirm it saved" : "Couldn't save"}
              <button
                type="button"
                onClick={() => void save(value)}
                className="underline underline-offset-2 cursor-pointer hover:text-text-primary"
              >
                Try again
              </button>
            </span>
          )}
        </span>
      </div>
      <p className={`${FIELD_HINT} mb-2`}>So you can tell your Profiles apart.</p>
      <input
        id={id}
        type="text"
        value={value}
        disabled={readOnly}
        onChange={(e) => onChange(e.target.value)}
        placeholder="What this Profile is for"
        className={INPUT}
      />
    </div>
  );
}
