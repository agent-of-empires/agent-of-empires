import { useEffect, useId, useLayoutEffect, useRef, useState, type RefObject } from "react";
import { updateProfileSettings, type SaveOutcome } from "../../lib/api";
import { FIELD_HINT, INPUT } from "../../lib/surfaces";
import { newestSave, refusedDraft, sendSave, setRefusedDraft, wasDeleted, watchRefusedDraft } from "./refusedDrafts";

/** How long typing must pause before the description saves. */
export const DESCRIPTION_SAVE_DELAY_MS = 600;

type Status = { kind: "idle" | "saving" | "saved" } | { kind: "error"; outcome: Exclude<SaveOutcome, "committed"> };

/** Where the field's text stands: typed and not yet committed, or committed with nothing newer. A refusal goes to
 *  the refused-drafts store. */
export type DraftState = "typed" | "committed";

interface Props {
  profile: string;
  /** The stored description, or null while it loads. */
  stored: string | null;
  readOnly?: boolean;
  onDraft: (state: DraftState) => void;
  /** Where the field files, under its Profile, a function that sends any unsaved text now, or awaits the save in flight,
   *  and resolves to its outcome; the parent awaits it before renaming, deleting or leaving. */
  flushers: RefObject<Map<string, () => Promise<SaveOutcome>>>;
}

/** Keyed by profile, so a switch remounts it and every save names the profile it was typed for. */
export function ProfileDescriptionField({ profile, stored, readOnly, onDraft, flushers }: Props) {
  const id = useId();
  // Text refused while the page was away comes back with its error, and the next flush resends it.
  const [seed] = useState(() => refusedDraft(profile));
  // What the user typed; until they type, the field shows the stored text, so a late load never replaces an edit.
  const [edited, setEdited] = useState<string | null>(seed?.text ?? null);
  const value = edited ?? stored ?? "";
  const [status, setStatus] = useState<Status>(seed ? { kind: "error", outcome: seed.outcome } : { kind: "idle" });
  const inputRef = useRef<HTMLInputElement>(null);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const waiting = useRef<string | null>(null);
  // Text whose newest save didn't commit; the next flush resends it. A newer save replaces it.
  const unsaved = useRef<string | null>(seed?.text ?? null);
  const latest = useRef<string | null>(seed?.text ?? null);
  // Whether the user typed on this mount; until then a refusal landing for this Profile replaces what it opened with.
  const typed = useRef(false);
  const mounted = useRef(true);

  const save = (text: string): Promise<SaveOutcome> => {
    unsaved.current = null;
    if (mounted.current) setStatus({ kind: "saving" });
    const trimmed = text.trim();
    return sendSave(profile, (isNewest) =>
      updateProfileSettings(profile, { description: trimmed ? trimmed : null }).then((outcome) => {
        if (!isNewest()) return outcome;
        unsaved.current = outcome === "committed" ? null : text;
        setRefusedDraft(profile, outcome === "committed" ? null : { text, outcome }, text);
        if (outcome === "committed" && waiting.current === null) onDraft("committed");
        // A save shows its outcome only while the field still holds the text it sent.
        if (mounted.current && latest.current === text) {
          setStatus(outcome === "committed" ? { kind: "saved" } : { kind: "error", outcome });
        }
        return outcome;
      }),
    );
  };

  const flush = async (): Promise<SaveOutcome> => {
    if (timer.current) clearTimeout(timer.current);
    timer.current = null;
    // Untyped, the field holds what the store had when it mounted, and a save sent before then may be newer: let every
    // save out answer first, then send only what the store still holds as refused, so older text never lands last.
    if (!typed.current && waiting.current === null) {
      let seen: Promise<SaveOutcome> | null = null;
      for (let out = newestSave(profile); out !== null && out !== seen; out = newestSave(profile)) {
        seen = out;
        await out;
      }
      if (!typed.current && waiting.current === null) unsaved.current = refusedDraft(profile)?.text ?? null;
    }
    const text = waiting.current ?? unsaved.current;
    waiting.current = null;
    if (text !== null) return save(text);
    return newestSave(profile) ?? "committed";
  };

  // Filed during the commit, so a click that lands before effects run still sends the text.
  useLayoutEffect(() => {
    const all = flushers.current;
    all.set(profile, flush);
    return () => {
      if (all.get(profile) === flush) all.delete(profile);
    };
  });

  // A save the page sent before this field mounted (leaving Settings and coming back before it answered) can land
  // after it: a refusal shows here as if seeded, and a commit replaces the older text the field opened with, so nothing
  // resends that text over it. Text typed on this mount stays.
  useEffect(
    () =>
      watchRefusedDraft(profile, seed, (draft, committed) => {
        if (typed.current) return;
        if (draft === null) {
          latest.current = committed;
          unsaved.current = null;
          setEdited(committed);
          setStatus(committed === null ? { kind: "idle" } : { kind: "saved" });
          return;
        }
        latest.current = draft.text;
        unsaved.current = draft.text;
        setEdited(draft.text);
        setStatus({ kind: "error", outcome: draft.outcome });
      }),
    [profile, seed],
  );

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      // A deleted Profile's text has nowhere to go, and a resend could land on a new Profile of the same name.
      if (!wasDeleted(profile)) void flush();
    };
    // flush reads refs only, so the unmount copy sends the latest waiting text.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const onChange = (text: string) => {
    setEdited(text);
    setStatus({ kind: "idle" });
    typed.current = true;
    latest.current = text;
    waiting.current = text;
    onDraft("typed");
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
                disabled={readOnly}
                onClick={() => {
                  // The button unmounts while saving, so keep the keyboard in the field it saves.
                  inputRef.current?.focus();
                  void save(value);
                }}
                className="underline underline-offset-2 cursor-pointer hover:text-text-primary disabled:cursor-not-allowed disabled:opacity-40"
              >
                Try again
              </button>
            </span>
          )}
        </span>
      </div>
      <p className={`${FIELD_HINT} mb-2`}>So you can tell your Profiles apart.</p>
      <input
        ref={inputRef}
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
