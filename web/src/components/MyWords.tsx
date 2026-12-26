import { useEffect, useRef, useState, type FormEvent } from "react";
import { Plus, Search } from "lucide-react";

import { useBusy } from "../hooks/useBusy";
import {
  deleteSpeechWord,
  explainSpeech,
  fetchSpeechWords,
  saveSpeechWord,
  type SpeechWord,
  type SpeechWords,
} from "../lib/api";
import {
  BUTTON_DANGER_GHOST_SM,
  BUTTON_GHOST_SM,
  BUTTON_PRIMARY_SM,
  CARD,
  FIELD_HINT,
  FIELD_LABEL,
  INPUT,
  SECTION_DESCRIPTION,
  SECTION_HEADING,
} from "../lib/surfaces";
import { isImeComposing } from "../lib/ime";
import { reportError, toastBus } from "../lib/toastBus";

const FIRST = 12;
const ROW =
  "grid w-full grid-cols-[minmax(0,2fr)_minmax(0,3fr)] items-center gap-3 px-4 text-left min-h-8 max-md:min-h-11 text-[15px] md:text-sm focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-brand-500";
const FILTER =
  "h-8 max-md:h-11 rounded-md px-2.5 text-[13px] md:text-meta text-text-secondary cursor-pointer aria-pressed:bg-surface-700 aria-pressed:text-text-primary focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500";

const contains = (text: string, part: string) => text.toLowerCase().includes(part.toLowerCase());

/** Where the user was when the answer came: `gone` once the form was closed, `elsewhere` with the focus outside it. */
type Left = "here" | "elsewhere" | "gone";

/** What is typed in a row that is not saved yet. */
type Draft = { word: string; heard: string };

function Edit({
  entry,
  isNew,
  draft = { word: entry.word, heard: entry.heard.join(", ") },
  onType,
  onSaved,
  onDeleted,
  onRestored,
  onCancel,
}: {
  entry: SpeechWord;
  isNew: boolean;
  draft: Draft | undefined;
  onType: (draft: Draft) => void;
  onSaved: (list: SpeechWords, left: Left, word: string) => void;
  onDeleted: (list: SpeechWords, left: Left) => void;
  onRestored: (list: SpeechWords) => void;
  onCancel: () => void;
}) {
  const { word, heard } = draft;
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
    const texts = untouched ? entry.heard : heard.split(/[,，、､،]/).filter((text) => text.trim());
    const result = await saveSpeechWord({ word, heard: texts }, isNew ? undefined : entry.word);
    setBusy(false);
    if (result.ok) onSaved(result, left(), word.trim().replace(/\s+/g, " "));
    else refused(explainSpeech(result));
  };
  const remove = async () => {
    setBusy(true);
    const result = await deleteSpeechWord(entry.word);
    setBusy(false);
    if (!result.ok) return refused(explainSpeech(result));
    onDeleted(result, left());
    toastBus.handler?.infoAction(`Deleted ${entry.word}`, "Undo", () => {
      void saveSpeechWord(entry).then((back) => {
        if (back.ok) onRestored(back);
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
              onChange={(e) => onType({ word: e.target.value, heard })}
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
              onChange={(e) => onType({ word, heard: e.target.value })}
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

function List({ list, onChange }: { list: SpeechWords; onChange: (list: SpeechWords) => void }) {
  const [query, setQuery] = useState("");
  const [onlyReplacing, setOnlyReplacing] = useState(false);
  const [byName, setByName] = useState(false);
  const [all, setAll] = useState(false);
  /** The word being edited, with its name when opened, or `adding` with the one typed in the search field, and
   *  `added` once it is in the list while its form is open again. */
  const [open, setOpen] = useState<{ word: string; opened: string } | { adding: string; added?: string } | null>(null);
  /** The row to keep in sight, and whether it gets the keyboard focus. */
  const [closed, setClosed] = useState<{ word: string; focus: boolean } | null>(null);
  /** Kept while another row is open or the search changes. */
  const [drafts, setDrafts] = useState<Record<string, Draft | undefined>>({});
  const search = useRef<HTMLInputElement>(null);

  const { words } = list;
  const typed = query.trim();
  const editing = open && "word" in open ? open.word : null;
  const adding = !!open && "adding" in open;
  const known = words.find((entry) => entry.word.toLowerCase() === typed.toLowerCase());
  const replacing = words.filter((entry) => entry.heard.length > 0);
  const added = open && "added" in open ? words.find((entry) => entry.word === open.added) : undefined;
  const found = words.filter(
    (entry) =>
      entry.word === editing ||
      (entry !== added &&
        (!onlyReplacing || entry.heard.length > 0) &&
        [entry.word, ...entry.heard].some((text) => contains(text, typed))),
  );
  const sorted = byName
    ? found.toSorted((a, b) => a.word.localeCompare(b.word, undefined, { sensitivity: "base" }))
    : found;
  const shown =
    all || typed ? sorted : sorted.filter((entry, index) => index < FIRST || entry.word === (editing ?? closed?.word));
  const key = adding && !added ? `add ${typed}` : `edit ${added?.word ?? editing}`;

  const edit = (word: string) => {
    setOpen({ word, opened: word });
    setClosed(null);
  };
  /** Not what was typed after it was sent. */
  const dropDraft = () => setDrafts((old) => (old[key] === drafts[key] ? { ...old, [key]: undefined } : old));
  const close = (word: string | null, focus = true) => {
    dropDraft();
    setOpen(null);
    setClosed(word === null ? null : { word, focus });
    if (word === null && focus) search.current?.focus();
  };
  /** Takes what was typed since a word was sent to the name it was saved under. */
  const follow = (word: string) => {
    const from = added?.word ?? editing ?? typed;
    setDrafts(({ [key]: draft, ...rest }) => ({
      ...rest,
      // A draft begun after Cancel still has the old name, and saving it would undo the rename.
      [`edit ${word}`]: draft?.word === from ? { ...draft, word } : draft,
    }));
    setOpen((now) => {
      if (now && "word" in now) return now.word === editing ? { ...now, word } : now;
      return now && (now.added ?? now.adding) === from ? { ...now, added: word } : now;
    });
  };
  const saved = (next: SpeechWords, left: Left, word: string) => {
    onChange(next);
    if (left === "gone") {
      dropDraft();
      return follow(word);
    }
    close(word, left === "here");
    setQuery("");
    if (!next.words.some((entry) => entry.word === word && entry.heard.length > 0)) setOnlyReplacing(false);
  };
  const deleted = (next: SpeechWords, left: Left) => {
    onChange(next);
    if (left === "gone") return dropDraft();
    close(null, left === "here");
    setQuery("");
  };
  const form = {
    draft: drafts[key],
    onType: (draft: Draft) => setDrafts((old) => ({ ...old, [key]: draft })),
    onSaved: saved,
    onDeleted: deleted,
    onRestored: onChange,
    onCancel: () => close(added?.word ?? editing),
  };

  return (
    <>
      <div className={`${CARD} overflow-hidden px-0!`}>
        <div className="border-b border-surface-700/40 p-2">
          <div className="relative">
            <Search
              size={15}
              aria-hidden
              className="pointer-events-none absolute left-3 top-1/2 -translate-y-1/2 text-text-dim"
            />
            <input
              ref={search}
              className={`${INPUT} pl-9!`}
              aria-label="Search or add a word"
              placeholder="Search or add a word"
              value={query}
              autoCapitalize="off"
              autoCorrect="off"
              spellCheck={false}
              onChange={(e) => {
                setQuery(e.target.value);
                if (e.target.value.trim()) setOnlyReplacing(false);
                setOpen(null);
                setClosed(null);
              }}
              onKeyDown={(e) => {
                if (e.key !== "Enter" || isImeComposing(e) || !typed) return;
                e.preventDefault();
                if (known) {
                  setOnlyReplacing(false);
                  edit(known.word);
                } else setOpen({ adding: typed });
              }}
            />
          </div>
          {words.length > 0 && (
            <div className="flex items-center gap-1 pt-2">
              <button
                type="button"
                aria-pressed={!onlyReplacing}
                className={FILTER}
                onClick={() => setOnlyReplacing(false)}
              >
                All {words.length}
              </button>
              <button
                type="button"
                aria-pressed={onlyReplacing}
                className={FILTER}
                onClick={() => setOnlyReplacing(true)}
              >
                Replacing {replacing.length}
              </button>
              <span className="flex-1" />
              <button type="button" className={FILTER} onClick={() => setByName(!byName)}>
                <span className="sr-only">Order: </span>
                {byName ? "A to Z" : "Newest first"}
              </button>
            </div>
          )}
        </div>
        {typed && !known && !adding && (
          <button
            type="button"
            className="flex min-h-9 w-full cursor-pointer items-center gap-2 border-b border-surface-700/40 px-4 text-left text-[15px] text-brand-500 max-md:min-h-11 md:text-sm"
            onClick={() => setOpen({ adding: typed })}
          >
            <Plus size={15} aria-hidden className="shrink-0" />
            <span className="truncate">Add “{typed}”</span>
          </button>
        )}
        {adding && <Edit entry={added ?? { word: typed, heard: [] }} isNew={!added} {...form} />}
        {shown.some((entry) => entry.word !== editing) && (
          <div className={`${ROW} min-h-7! max-md:min-h-8! text-[12px]! md:text-meta! text-text-secondary`} aria-hidden>
            <span>Word</span>
            <span>Always written for</span>
          </div>
        )}
        <ul className="divide-y divide-surface-700/30">
          {shown.map((entry) => (
            <li key={open && "word" in open && editing === entry.word ? `open ${open.opened}` : `row ${entry.word}`}>
              {editing === entry.word ? (
                <Edit entry={entry} isNew={false} {...form} />
              ) : (
                <button
                  type="button"
                  autoFocus={closed?.focus && closed.word === entry.word}
                  aria-label={
                    entry.heard.length
                      ? `Edit ${entry.word}, always written for ${entry.heard.join(", ")}`
                      : `Edit ${entry.word}`
                  }
                  className={`${ROW} cursor-pointer hover:bg-surface-700/40`}
                  onClick={() => edit(entry.word)}
                >
                  <span className="truncate text-text-primary">{entry.word}</span>
                  <span className="truncate text-text-secondary">{entry.heard.join(", ")}</span>
                </button>
              )}
            </li>
          ))}
        </ul>
        {!shown.length && !adding && (
          <p className="px-4 py-3 text-[15px] text-text-secondary md:text-sm">
            {typed ? "No word matches." : "No words yet."}
          </p>
        )}
        {shown.length < sorted.length && (
          <button
            type="button"
            className="min-h-10 w-full cursor-pointer border-t border-surface-700/40 text-[14px] text-text-secondary hover:text-text-primary max-md:min-h-11 md:text-body"
            onClick={() => {
              setAll(true);
              // This button goes away, so the first new row takes the focus.
              const next = sorted.find((entry) => !shown.includes(entry));
              if (next) setClosed({ word: next.word, focus: true });
            }}
          >
            Show all {sorted.length}
          </button>
        )}
      </div>
      {list.hinted < words.length && (
        <p className={`${FIELD_HINT} px-1 md:px-0`}>
          The {list.hinted} words you used last are sent as hints. Replacements always work.
        </p>
      )}
    </>
  );
}

/** Every open list: a change can be answered after the list that sent it was closed and opened again. */
const lists = new Set<(list: SpeechWords) => void>();
const show = (list: SpeechWords) => lists.forEach((set) => set(list));

/** Words the user's own Speech server should know, and what to write instead of what it hears. */
export function MyWords() {
  const [list, setList] = useState<SpeechWords | null>(null);
  const [failed, setFailed] = useState<string | null>(null);

  useEffect(() => {
    let live = true;
    lists.add(setList);
    void fetchSpeechWords().then((next) => {
      if (!live) return;
      if (next.ok) setList(next);
      else setFailed(explainSpeech(next));
    });
    return () => {
      live = false;
      lists.delete(setList);
    };
  }, []);

  return (
    <section aria-label="My words" className="space-y-2.5 pt-6">
      <h3 className={SECTION_HEADING}>My words</h3>
      <p className={SECTION_DESCRIPTION}>
        Helps your own Speech server spell your words, also when you dictate into a plugin page. The list is kept on
        aoe&apos;s computer and goes only to that server.
      </p>
      {list ? (
        <List list={list} onChange={show} />
      ) : (
        <p className="px-1 text-sm break-words text-text-secondary md:px-0">{failed ?? "Loading..."}</p>
      )}
    </section>
  );
}
