import { useEffect, useRef, useState, type FormEvent } from "react";

import { useBusy } from "../hooks/useBusy";
import {
  cleanSpeechWord,
  deleteSpeechWord,
  explainSpeech,
  saveSpeechWord,
  type SpeechWord,
  type SpeechWords,
} from "../lib/api";
import { isImeComposing } from "../lib/ime";
import { BUTTON_DANGER_GHOST_SM, BUTTON_GHOST_SM, BUTTON_PRIMARY_SM, FIELD_LABEL, INPUT } from "../lib/surfaces";
import { reportError, toastBus } from "../lib/toastBus";

/** Where the user was when the answer came: `gone` once the form was closed, `elsewhere` with the focus outside it. */
export type Left = "here" | "elsewhere" | "gone";

/** What is typed in a row that is not saved yet: only the fields typed in, since a save can still change the others. */
export type WordDraft = {
  word?: string;
  heard?: string;
  /** The word's texts in the list when `heard` was first typed in. */
  was?: string[];
};

/** Adds or edits one of My words, in the place of its row. */
export function MyWordForm({
  entry,
  isNew,
  replaces = isNew ? undefined : entry.word,
  was = entry.heard,
  draft,
  onType,
  onSaved,
  onDeleted,
  onRestored,
  onCancel,
}: {
  entry: SpeechWord;
  isNew: boolean;
  /** The word in the list that this one takes the place of. */
  replaces?: string;
  /** The texts that word has in the list. */
  was?: string[];
  draft: WordDraft | undefined;
  onType: (draft: WordDraft) => void;
  /** `was` are the texts the edit began with. */
  onSaved: (list: SpeechWords, left: Left, sent: SpeechWord, was: string[]) => void;
  /** With this and the next, a word that is not new can be deleted. */
  onDeleted?: (list: SpeechWords, left: Left) => void;
  onRestored?: (list: SpeechWords) => void;
  onCancel: () => void;
}) {
  const { word = entry.word, heard = entry.heard.join(", ") } = draft ?? {};
  const [busy, setBusy] = useBusy();
  const [error, setError] = useState<string | null>(null);
  const first = useRef<HTMLInputElement>(null);
  const form = useRef<HTMLFormElement>(null);
  const open = useRef(false);
  useEffect(() => {
    open.current = true;
    return () => {
      open.current = false;
    };
  }, []);

  const left = (): Left => {
    if (!open.current) return "gone";
    // Safari does not focus a clicked button, so the focus may be nowhere.
    const focused = document.activeElement;
    return focused === document.body || form.current?.contains(focused) ? "here" : "elsewhere";
  };
  const refused = (why: string) => {
    if (!open.current) return reportError(`${entry.word}: ${why}`);
    setError(why);
    if (document.activeElement === document.body) first.current?.focus();
  };
  const submit = async (e: FormEvent) => {
    e.preventDefault();
    if (busy) return;
    setBusy(true);
    // Another Client may have saved a text with a comma in it.
    const untouched = heard === entry.heard.join(", ");
    const texts = untouched ? entry.heard : heard.split(/[,，、､،]/).map(cleanSpeechWord);
    const wanted = cleanSpeechWord(word);
    // The Daemon does not keep the word itself, and Undo must name only texts it kept.
    const sent = { word: wanted, heard: texts.filter((text) => text && text !== wanted) };
    const began = draft?.was ?? was;
    const result = await saveSpeechWord(sent, replaces, began);
    setBusy(false);
    if (result.ok) onSaved(result, left(), sent, began);
    else refused(explainSpeech(result));
  };
  const remove = async () => {
    setBusy(true);
    const result = await deleteSpeechWord(entry.word);
    setBusy(false);
    if (!result.ok) return refused(explainSpeech(result));
    onDeleted?.(result, left());
    toastBus.handler?.infoAction(`Deleted ${entry.word}`, "Undo", () => {
      void saveSpeechWord(entry).then((back) => {
        if (back.ok) onRestored?.(back);
        else reportError(explainSpeech(back));
      });
    });
  };

  return (
    <form
      ref={form}
      onSubmit={(e) => void submit(e)}
      onKeyDown={(e) => {
        if (e.key === "Escape" && !isImeComposing(e)) onCancel();
      }}
      data-owns-escape="open"
      className="bg-surface-900/60 px-4 py-3"
    >
      <fieldset disabled={busy} className="min-w-0 space-y-3">
        <div className="grid gap-3 md:grid-cols-[2fr_3fr]">
          <label>
            <span className={FIELD_LABEL}>Word</span>
            <input
              ref={first}
              className={INPUT}
              value={word}
              autoFocus
              autoCapitalize="off"
              autoCorrect="off"
              spellCheck={false}
              onChange={(e) => onType({ ...draft, word: e.target.value })}
            />
          </label>
          <label>
            <span className={FIELD_LABEL}>Always write it for</span>
            <input
              className={INPUT}
              value={heard}
              placeholder="Optional, with commas between"
              autoCapitalize="off"
              autoCorrect="off"
              spellCheck={false}
              onChange={(e) => onType({ was, ...draft, heard: e.target.value })}
            />
          </label>
        </div>
        {error && (
          <p role="alert" className="text-[13px] md:text-body text-status-error-text">
            {error}
          </p>
        )}
        <div className="flex items-center gap-2">
          {!isNew && (
            <button type="button" className={BUTTON_DANGER_GHOST_SM} onClick={() => void remove()}>
              Delete
            </button>
          )}
          <span className="flex-1" />
          <button type="button" className={BUTTON_GHOST_SM} onClick={onCancel}>
            Cancel
          </button>
          <button type="submit" disabled={!word.trim()} className={BUTTON_PRIMARY_SM}>
            {isNew ? "Add" : "Save"}
          </button>
        </div>
      </fieldset>
    </form>
  );
}
