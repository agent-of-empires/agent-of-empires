import { useEffect, useState } from "react";

import {
  changeSpeechSuggestions,
  explainSpeech,
  fetchSpeechSuggestions,
  fixKey,
  lower,
  sameText,
  type SpeechFix,
  type SpeechSuggestions,
  type SpeechWord,
  type SpeechWords,
} from "../lib/api";

export type WaitingFix = SpeechSuggestions["waiting"][number];
/** What the user chose for a row. It stays in its place with Undo, so the next tap does not hit a row that moved. */
export type FixChoice =
  | "dismissed"
  | {
      word: string;
      /** The word as this row found it, or null when a save made it. */
      from: string | null;
      /** Without any there is no Undo: it changed nothing, or no answer came. */
      saves: { id: string; word: string }[];
    };

/** As the Daemon judges it: already replaced, or another word of the list. */
const settled = ({ heard, wanted }: SpeechFix, words: SpeechWord[]) =>
  words.some(
    (known) =>
      known.heard.some((text) => sameText(text, heard)) ||
      (sameText(known.word, heard) && !sameText(known.word, wanted)),
  );

const look = (words: SpeechWord[], word: string) => JSON.stringify(words.find((known) => sameText(known.word, word)));

/** The fixes that wait to become one of `words`, and what was chosen for them since the page opened. */
export function useSuggestedWords(words: SpeechWord[], onChanged: () => void) {
  const [list, setList] = useState<SpeechSuggestions | null>(null);
  const [failed, setFailed] = useState<string | null>(null);
  const [choices, setChoices] = useState<Record<string, FixChoice | undefined>>({});
  /** Each word as the last change from a row here left it. */
  const [left, setLeft] = useState<Record<string, string | undefined>>({});

  useEffect(() => {
    let live = true;
    void fetchSpeechSuggestions().then((next) => {
      if (!live) return;
      if (next.ok) setList(next);
      else setFailed(explainSpeech(next));
    });
    return () => {
      live = false;
    };
  }, []);

  const rows = (list?.waiting ?? []).filter((fix) => choices[fixKey(fix)] || !settled(fix, words));
  /** Returns why it failed. */
  const change = async (what: Parameters<typeof changeSpeechSuggestions>[0]) => {
    const next = await changeSpeechSuggestions(what);
    if (!next.ok) return explainSpeech(next);
    setList((old) => {
      const known = old?.waiting ?? [];
      const keys = new Set(known.map(fixKey));
      // Rows keep their place.
      return { ...next, waiting: [...known, ...next.waiting.filter((fix) => !keys.has(fixKey(fix)))] };
    });
    onChanged();
    return null;
  };
  const choose = (fix: SpeechFix, choice: FixChoice | undefined) =>
    setChoices((old) => ({ ...old, [fixKey(fix)]: choice }));
  const leave = (changed: string[], { words }: SpeechWords) =>
    setLeft((old) => ({ ...old, ...Object.fromEntries(changed.map((word) => [lower(word), look(words, word)])) }));
  // Made again it is another word, which the saves from here are not part of.
  const gone = Object.keys(left).filter((word) => left[word] && !look(words, word));
  if (gone.length) leave(gone, { words, hinted: 0 });
  const added = (fix: SpeechFix, word: string, next: SpeechWords) => {
    const { saved } = next;
    if (saved) leave([word], next);
    setChoices((old) => {
      const known = old[fixKey(fix)];
      const before = known && known !== "dismissed" ? known : { from: word, saves: [] };
      // It can be saved again from a form opened meanwhile, also as another word, and Undo then takes all back.
      const saves = saved ? [...before.saves, { id: saved.id, word }] : before.saves;
      return { ...old, [fixKey(fix)]: { word, from: saved?.new ? null : before.from, saves } };
    });
  };

  return {
    list,
    failed,
    rows,
    /** Null until known. */
    waiting: list && rows.filter((fix) => !choices[fixKey(fix)]).length,
    choice: (fix: SpeechFix) => choices[fixKey(fix)],
    /** A word edited in the list since then has no Undo in its rows. */
    undoable: (choice: FixChoice | undefined) => {
      if (choice === "dismissed") return true;
      const now = choice?.saves.length && look(words, choice.word);
      return !!now && left[lower(choice.word)] === now;
    },
    added,
    undone: (fix: SpeechFix, changed: string[], next: SpeechWords) => {
      leave(changed, next);
      choose(fix, undefined);
    },
    turn: (on: boolean) => change({ on }),
    dismiss: async ({ heard, wanted }: SpeechFix, away: boolean) => {
      const fix = { heard, wanted };
      const why = await change(away ? { dismiss: fix } : { bring_back: fix });
      if (why === null) choose(fix, away ? "dismissed" : undefined);
      return why;
    },
  };
}
