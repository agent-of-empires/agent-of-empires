import { useEffect, useState } from "react";

import {
  changeSpeechSuggestions,
  explainSpeech,
  fetchSpeechSuggestions,
  type SpeechFix,
  type SpeechSuggestions,
  type SpeechWord,
} from "../lib/api";

export type WaitingFix = SpeechSuggestions["waiting"][number];
/** What the user chose for a row. It stays in its place with Undo, so the next tap does not hit a row that moved. */
export type FixChoice = "dismissed" | { added: SpeechWord; before: SpeechWord | undefined };

const same = (a: string, b: string) => a.toLowerCase() === b.toLowerCase();
export const fixKey = ({ heard, wanted }: SpeechFix) => `${heard}\n${wanted}`.toLowerCase();
/** As the Daemon judges it: already replaced, or another word of the list. */
const settled = ({ heard, wanted }: SpeechFix, words: SpeechWord[]) =>
  words.some(
    (known) => known.heard.some((text) => same(text, heard)) || (same(known.word, heard) && !same(known.word, wanted)),
  );

/** The fixes that wait to become one of `words`, and what was chosen for them since the page opened. */
export function useSuggestedWords(words: SpeechWord[], onChanged: () => void) {
  const [list, setList] = useState<SpeechSuggestions | null>(null);
  const [failed, setFailed] = useState<string | null>(null);
  const [choices, setChoices] = useState<Record<string, FixChoice | undefined>>({});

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

  return {
    list,
    failed,
    rows,
    /** Null until known. */
    waiting: list && rows.filter((fix) => !choices[fixKey(fix)]).length,
    choice: (fix: SpeechFix) => choices[fixKey(fix)],
    choose,
    turn: (on: boolean) => change({ on }),
    dismiss: async ({ heard, wanted }: SpeechFix, away: boolean) => {
      const fix = { heard, wanted };
      const why = await change(away ? { dismiss: fix } : { bring_back: fix });
      if (why === null) choose(fix, away ? "dismissed" : undefined);
      return why;
    },
  };
}
