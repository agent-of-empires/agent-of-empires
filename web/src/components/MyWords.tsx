import { useEffect, useRef, useState } from "react";
import { ArrowDownAZ, ArrowDownUp, Plus, Search } from "lucide-react";

import { explainSpeech, fetchSpeechWords, type SpeechWord, type SpeechWords } from "../lib/api";
import { useSuggestedWords } from "../hooks/useSuggestedWords";
import { CARD, FIELD_HINT, INPUT, SECTION_DESCRIPTION, SECTION_HEADING } from "../lib/surfaces";
import { isImeComposing } from "../lib/ime";
import { MyWordForm, type Left, type WordDraft } from "./MyWordForm";
import { SuggestedWords } from "./SuggestedWords";

const FIRST = 12;
const COLUMNS = "grid w-full grid-cols-[minmax(0,2fr)_minmax(0,3fr)] items-center gap-3";
const ROW = `${COLUMNS} px-4 text-left min-h-8 max-md:min-h-11 text-[15px] md:text-sm focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-brand-500`;
const FILTER =
  "h-8 max-md:h-11 whitespace-nowrap rounded-md px-2.5 max-md:px-2 max-[359px]:px-1! text-[13px] md:text-meta text-text-secondary cursor-pointer aria-pressed:bg-surface-700 aria-pressed:text-text-primary focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500";

const contains = (text: string, part: string) => text.toLowerCase().includes(part.toLowerCase());

type View = "all" | "replacing" | "suggested";

function List({
  list,
  onChange,
  onSuggested,
  showSuggested,
}: {
  list: SpeechWords;
  onChange: (list: SpeechWords) => void;
  onSuggested: () => void;
  showSuggested: object | null;
}) {
  const [query, setQuery] = useState("");
  const [view, setView] = useState<View>("all");
  const [followed, setFollowed] = useState<object | null>(null);
  if (showSuggested !== followed) {
    setFollowed(showSuggested);
    if (showSuggested) setView("suggested");
  }
  const [byName, setByName] = useState(false);
  const [all, setAll] = useState(false);
  /** The word being edited, with its name when opened, or `adding` with the one typed in the search field, and
   *  `added` once it is in the list while its form is open again. */
  const [open, setOpen] = useState<{ word: string; opened: string } | { adding: string; added?: string } | null>(null);
  /** The row to keep in sight, and whether it gets the keyboard focus. */
  const [closed, setClosed] = useState<{ word: string; focus: boolean } | null>(null);
  /** Kept while another row is open or the search changes. */
  const [drafts, setDrafts] = useState<Record<string, WordDraft | undefined>>({});
  const search = useRef<HTMLInputElement>(null);

  const { words } = list;
  const suggested = useSuggestedWords(words, onSuggested);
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
        (view !== "replacing" || entry.heard.length > 0) &&
        [entry.word, ...entry.heard].some((text) => contains(text, typed))),
  );
  const sorted = byName
    ? found.toSorted((a, b) => a.word.localeCompare(b.word, undefined, { sensitivity: "base" }))
    : found;
  const shown =
    all || typed ? sorted : sorted.filter((entry, index) => index < FIRST || entry.word === (editing ?? closed?.word));
  const [order, OrderIcon] = byName ? (["A to Z", ArrowDownAZ] as const) : (["Newest first", ArrowDownUp] as const);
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
  const unsaved = ({ word, heard }: SpeechWord) => {
    const draft = drafts[`edit ${word}`];
    return !!draft && ((draft.word ?? word) !== word || (draft.heard ?? heard.join(", ")) !== heard.join(", "));
  };
  /** Takes what was typed since a word was sent to the name it was saved under. */
  const follow = (sent: SpeechWord) => {
    const { word } = sent;
    const from = added?.word ?? editing ?? typed;
    setDrafts(({ [key]: draft, ...rest }) => ({
      ...rest,
      [`edit ${word}`]: draft?.heard === undefined ? draft : { ...draft, was: sent.heard },
    }));
    setOpen((now) => {
      if (now && "word" in now) return now.word === editing ? { ...now, word } : now;
      return now && (now.added ?? now.adding) === from ? { ...now, added: word } : now;
    });
  };
  const saved = (next: SpeechWords, left: Left, sent: SpeechWord) => {
    const { word } = sent;
    onChange(next);
    if (left === "gone") {
      dropDraft();
      return follow(sent);
    }
    close(word, left === "here");
    setQuery("");
    if (view === "suggested" || !next.words.some((entry) => entry.word === word && entry.heard.length > 0))
      setView("all");
  };
  const deleted = (next: SpeechWords, left: Left) => {
    onChange(next);
    if (left === "gone") return dropDraft();
    close(null, left === "here");
    setQuery("");
  };
  const form = {
    draft: drafts[key],
    onType: (draft: WordDraft) => setDrafts((old) => ({ ...old, [key]: draft })),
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
                if (e.target.value.trim() && view === "replacing") setView("all");
                setOpen(null);
                setClosed(null);
              }}
              onKeyDown={(e) => {
                if (e.key !== "Enter" || isImeComposing(e) || !typed) return;
                e.preventDefault();
                if (known) {
                  setView("all");
                  edit(known.word);
                } else setOpen({ adding: typed });
              }}
            />
          </div>
          <div className="flex items-center gap-1 pt-2" role="group" aria-label="Show">
            {(
              [
                ["all", "All", words.length],
                ["replacing", "Replacing", replacing.length],
                ["suggested", "Suggested", suggested.waiting],
              ] as const
            ).map(([id, label, count]) => (
              <button key={id} type="button" aria-pressed={view === id} className={FILTER} onClick={() => setView(id)}>
                {label} {count}
              </button>
            ))}
          </div>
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
        {adding && <MyWordForm entry={added ?? { word: typed, heard: [] }} isNew={!added} {...form} />}
        <SuggestedWords
          suggested={suggested}
          hidden={view !== "suggested"}
          typed={typed}
          words={words}
          onChange={onChange}
        />
        {view !== "suggested" && (
          <>
            {shown.some((entry) => entry.word !== editing) && (
              <div className={`${COLUMNS} px-4 text-[12px] text-text-secondary md:text-meta`}>
                <span aria-hidden>Word</span>
                <span className="flex items-center justify-between">
                  <span aria-hidden>Always written for</span>
                  <button
                    type="button"
                    aria-label={`Order: ${order}`}
                    title={order}
                    className={`${FILTER} -mr-2.5 max-md:w-11 max-md:px-0`}
                    onClick={() => setByName(!byName)}
                  >
                    <OrderIcon size={16} aria-hidden className="mx-auto md:hidden" />
                    <span className="max-md:hidden">{order}</span>
                  </button>
                </span>
              </div>
            )}
            <ul className="divide-y divide-surface-700/30">
              {shown.map((entry) => (
                <li
                  key={open && "word" in open && editing === entry.word ? `open ${open.opened}` : `row ${entry.word}`}
                >
                  {editing === entry.word ? (
                    <MyWordForm entry={entry} isNew={false} {...form} />
                  ) : (
                    <button
                      type="button"
                      autoFocus={closed?.focus && closed.word === entry.word}
                      aria-label={[
                        `Edit ${entry.word}`,
                        ...(entry.heard.length ? [`always written for ${entry.heard.join(", ")}`] : []),
                        ...(unsaved(entry) ? ["not saved"] : []),
                      ].join(", ")}
                      className={`${ROW} cursor-pointer hover:bg-surface-700/40`}
                      onClick={() => edit(entry.word)}
                    >
                      <span className="truncate text-text-primary">{entry.word}</span>
                      <span className="flex min-w-0 items-center gap-2">
                        <span className="truncate text-text-secondary">{entry.heard.join(", ")}</span>
                        {unsaved(entry) && (
                          <span className="ml-auto shrink-0 text-meta text-status-warning-text">Not saved</span>
                        )}
                      </span>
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
          </>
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
export function MyWords({
  onSuggested = () => {},
  showSuggested = null,
}: {
  onSuggested?: () => void;
  /** A new object opens the suggested words. */
  showSuggested?: object | null;
}) {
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
        <List
          list={list}
          onChange={(next) => {
            show(next);
            onSuggested();
          }}
          onSuggested={onSuggested}
          showSuggested={showSuggested}
        />
      ) : (
        <p className="px-1 text-sm break-words text-text-secondary md:px-0">{failed ?? "Loading..."}</p>
      )}
    </section>
  );
}
