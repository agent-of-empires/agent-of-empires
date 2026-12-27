import { useRef, useState } from "react";
import { flushSync } from "react-dom";
import { Check, X } from "lucide-react";

import {
  addSpeechFix,
  cleanSpeechWord,
  explainSpeech,
  sameText,
  undoSpeechWord,
  type SpeechWord,
  type SpeechWords,
} from "../lib/api";
import { useBusy } from "../hooks/useBusy";
import { fixKey, type FixChoice, type useSuggestedWords, type WaitingFix } from "../hooks/useSuggestedWords";
import { BUTTON_GHOST_SM, BUTTON_SECONDARY_SM, FIELD_HINT } from "../lib/surfaces";
import { MyWordForm, type Left, type WordDraft } from "./MyWordForm";
import { SUGGEST_WORDS_ROW } from "./settings/settingsSearchRows";
import { SuggestionSwitch } from "./settings/suggestionsShared";

const FIRST = 12;
const FOOT =
  "min-h-10 w-full cursor-pointer border-t border-surface-700/40 text-[14px] text-text-secondary hover:text-text-primary max-md:min-h-11 md:text-body";
const NOTE = "px-4 py-3 text-[15px] text-text-secondary md:text-sm";
const COLUMNS =
  "md:grid md:grid-cols-[minmax(0,1fr)_minmax(0,1fr)_4.5rem_8.5rem] md:gap-3 items-center px-4 md:text-sm";

/** For a button that takes the place of a pressed one, unless the user moved on meanwhile. */
const takeFocus = (button: HTMLButtonElement | null) => {
  if (document.activeElement === document.body) button?.focus();
};

function Row({
  fix,
  choice,
  words,
  onChange,
  onChoice,
  dismiss,
}: {
  fix: WaitingFix;
  choice: FixChoice | undefined;
  words: SpeechWord[];
  onChange: (list: SpeechWords) => void;
  onChoice: (choice: FixChoice | undefined) => void;
  /** Dismisses it or brings it back, and returns why that failed. */
  dismiss: (away: boolean) => Promise<string | null>;
}) {
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState<WordDraft>();
  const [busy, setBusy] = useBusy();
  const [error, setError] = useState<string | null>(null);
  /** What the focus goes back to when the button with it is gone. */
  const [pressed, setPressed] = useState<"action" | "change" | null>(null);

  const done = choice === "dismissed" ? undefined : choice;
  const word = done?.added.word ?? fix.wanted;
  const before = words.find((known) => sameText(known.word, word));
  /** The word as it was before this row changed it. */
  const known = done ? done.before : before;
  /** Another name typed in the form means another word, not a new name for this one. */
  const other = !!known && draft?.word !== undefined && !sameText(cleanSpeechWord(draft.word), known.word);
  const entry =
    before && !other
      ? {
          word: !done && sameText(fix.heard, fix.wanted) ? fix.wanted : before.word,
          heard: done ? before.heard : [...before.heard, fix.heard],
        }
      : { word: before?.word ?? word, heard: [fix.heard] };
  const added = (list: SpeechWords, sent: SpeechWord, before: SpeechWord | undefined, left: Left) => {
    onChange(list);
    const now = list.words.find((known) => known.word === sent.word);
    if (now) onChoice({ added: now, sent, before });
    // The form was closed meanwhile, and what is typed in it since is not saved.
    if (left === "gone") return setDraft((typed) => typed && { ...typed, was: sent.heard });
    setPressed("action");
    setEditing(false);
    setDraft(undefined);
  };
  const act = async (work: () => Promise<string | null>) => {
    if (busy) return;
    setBusy(true);
    setPressed("action");
    setError(await work());
    setBusy(false);
  };
  const add = () =>
    act(async () => {
      const { result, before, sent } = await addSpeechFix(fix);
      if (!result.ok) return explainSpeech(result);
      added(result, sent, before, "here");
      return null;
    });
  const undo = () =>
    act(async () => {
      if (choice === "dismissed" || !choice) return dismiss(false);
      const result = await undoSpeechWord(choice.sent, choice.before);
      if (!result.ok) return explainSpeech(result);
      onChange(result);
      onChoice(undefined);
      return null;
    });

  const problem = error && (
    <p role="alert" className="px-4 pb-2 text-[13px] text-status-error-text md:text-body">
      {error}
    </p>
  );
  if (choice && !editing) {
    // An edit made in the list since then is not undone with it.
    const undoable =
      choice === "dismissed" ||
      words.some((known) => known.word === word && known.heard.join("\n") === choice.added.heard.join("\n"));
    return (
      <>
        <div className="flex min-h-10 items-center gap-2 px-4 text-[14px] text-text-secondary max-md:min-h-14 md:text-sm">
          {choice !== "dismissed" && <Check size={15} aria-hidden className="shrink-0 text-status-running" />}
          <span role="status" className="min-w-0 flex-1 truncate">
            {choice === "dismissed" ? "Dismissed " : "Added "}
            <span className="text-text-primary">{word}</span>
            {choice !== "dismissed" && " to My words"}
          </span>
          {undoable && (
            <button
              type="button"
              ref={pressed ? takeFocus : undefined}
              aria-label={`Undo ${word}`}
              className={BUTTON_GHOST_SM}
              onClick={() => void undo()}
            >
              Undo
            </button>
          )}
        </div>
        {problem}
      </>
    );
  }
  if (editing)
    return (
      <MyWordForm
        entry={entry}
        isNew
        replaces={other ? undefined : before?.word}
        was={before?.heard ?? []}
        draft={draft}
        onType={setDraft}
        onSaved={(list, left, sent, began) => {
          // Undo goes back to what the edit began with, not to texts others added since.
          const back = done ? done.before : before && { word: before.word, heard: began };
          added(list, sent, other ? undefined : back, left);
        }}
        onCancel={() => {
          setPressed("change");
          setDraft(undefined);
          setEditing(false);
        }}
      />
    );
  const times = `${fix.times} times`;
  return (
    <>
      <div className={`flex min-h-10 gap-2 max-md:min-h-14 max-md:py-1.5 ${COLUMNS}`}>
        <button
          type="button"
          ref={pressed === "change" ? takeFocus : undefined}
          disabled={busy}
          aria-label={`Change ${fix.wanted} for ${fix.heard} before adding, fixed ${times}`}
          className="min-w-0 flex-1 cursor-pointer rounded-md text-left focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500 md:col-span-3 md:grid md:min-h-10 md:grid-cols-[minmax(0,1fr)_minmax(0,1fr)_4.5rem] md:items-center md:gap-3"
          onClick={() => setEditing(true)}
        >
          <span className="truncate text-text-secondary max-md:hidden">{fix.heard}</span>
          <span className="block truncate text-[15px] text-text-primary md:text-sm">{fix.wanted}</span>
          <span className="block truncate text-[13px] text-text-secondary md:hidden">
            for “{fix.heard}”, {times}
          </span>
          <span className="text-meta tabular-nums text-text-secondary max-md:hidden">{times}</span>
        </button>
        <span className="flex shrink-0 items-center justify-end gap-1">
          <button
            type="button"
            ref={pressed === "action" ? takeFocus : undefined}
            disabled={busy}
            aria-label={`Add ${fix.wanted}`}
            className={BUTTON_SECONDARY_SM}
            onClick={() => void add()}
          >
            Add
          </button>
          <button
            type="button"
            disabled={busy}
            aria-label={`Dismiss ${fix.wanted}`}
            className={`${BUTTON_GHOST_SM} max-md:w-11 max-md:px-0!`}
            onClick={() => void act(() => dismiss(true))}
          >
            <span className="max-md:hidden">Dismiss</span>
            <X size={18} aria-hidden className="mx-auto md:hidden" />
          </button>
        </span>
      </div>
      {problem}
    </>
  );
}

/** What the user fixed in two messages after dictating, to add to My words. Nothing is added by itself. */
export function SuggestedWords({
  suggested: { list, failed, rows, choice, choose, turn, dismiss },
  hidden,
  typed,
  words,
  onChange,
}: {
  suggested: ReturnType<typeof useSuggestedWords>;
  /** It stays mounted, so that nothing typed here is lost. */
  hidden: boolean;
  /** The search text. */
  typed: string;
  words: SpeechWord[];
  onChange: (list: SpeechWords) => void;
}) {
  const [all, setAll] = useState(false);
  const items = useRef<HTMLUListElement>(null);
  const dismissedButton = useRef<HTMLButtonElement>(null);
  const onSwitch = useRef<HTMLButtonElement>(null);
  const [showDismissed, setShowDismissed] = useState(false);
  const [error, setError] = useState<string | null>(null);

  if (!list) return hidden ? null : <p className={`${NOTE} break-words`}>{failed ?? "Loading..."}</p>;
  const found = rows.filter(
    ({ heard, wanted }) => !typed || [heard, wanted].some((text) => text.toLowerCase().includes(typed.toLowerCase())),
  );
  const shown = new Set((all || typed ? found : found.slice(0, FIRST)).map(fixKey));
  return (
    <div hidden={hidden}>
      {shown.size > 0 && (
        <div className={`hidden min-h-7 text-text-secondary ${COLUMNS} md:text-meta!`} aria-hidden>
          <span>Heard</span>
          <span>You wrote</span>
          <span>Fixed</span>
        </div>
      )}
      <ul ref={items} className="divide-y divide-surface-700/30">
        {rows.map((fix) => (
          <li key={fixKey(fix)} hidden={!shown.has(fixKey(fix))}>
            <Row
              fix={fix}
              choice={choice(fix)}
              words={words}
              onChange={onChange}
              onChoice={(next) => choose(fix, next)}
              dismiss={(away) => dismiss(fix, away)}
            />
          </li>
        ))}
      </ul>
      {!shown.size && (
        <p className={NOTE}>
          {typed
            ? "No suggestion matches."
            : list.on
              ? "Nothing waits. Fix the same word in two dictated messages, and it shows up here."
              : "Nothing waits."}
        </p>
      )}
      {shown.size < found.length && (
        <button
          type="button"
          className={FOOT}
          onClick={() => {
            const next = rows.indexOf(found[FIRST]!);
            flushSync(() => setAll(true));
            // This button is gone, so the first new row takes the focus.
            items.current?.children[next]?.querySelector("button")?.focus();
          }}
        >
          Show all {found.length}
        </button>
      )}
      {list.dismissed.length > 0 && (
        <button
          ref={dismissedButton}
          type="button"
          aria-expanded={showDismissed}
          className={FOOT}
          onClick={() => setShowDismissed(!showDismissed)}
        >
          Dismissed {list.dismissed.length}
        </button>
      )}
      {showDismissed && (
        <ul className="divide-y divide-surface-700/30 border-t border-surface-700/40">
          {list.dismissed.map((fix) => (
            <li key={fixKey(fix)} className="flex min-h-10 items-center gap-2 px-4 max-md:min-h-14">
              <span className="min-w-0 flex-1 truncate text-[14px] text-text-secondary md:text-sm">
                <span className="text-text-primary">{fix.wanted}</span> for “{fix.heard}”
              </span>
              <button
                type="button"
                aria-label={`Bring back ${fix.wanted}`}
                className={BUTTON_GHOST_SM}
                onClick={() =>
                  void dismiss(fix, false).then((why) => {
                    // Its row is gone then, and with the last one the button above the rows too.
                    flushSync(() => setError(why));
                    takeFocus(dismissedButton.current ?? onSwitch.current);
                  })
                }
              >
                Bring back
              </button>
            </li>
          ))}
        </ul>
      )}
      <div className="flex items-center gap-3 border-t border-surface-700/40 px-4 py-2.5">
        <div className="min-w-0 flex-1" data-settings-anchor={SUGGEST_WORDS_ROW.id}>
          <div className="text-[15px] text-text-primary md:text-sm">{SUGGEST_WORDS_ROW.label}</div>
          <p className={FIELD_HINT}>
            {list.on
              ? "aoe keeps what was heard, what you wrote, how often and when, on its own computer."
              : "aoe notices nothing new."}
          </p>
          {error && (
            <p role="alert" className="text-[13px] text-status-error-text md:text-body">
              {error}
            </p>
          )}
        </div>
        <SuggestionSwitch
          ref={onSwitch}
          checked={list.on}
          label={SUGGEST_WORDS_ROW.label}
          onChange={(on) => void turn(on).then(setError)}
        />
      </div>
    </div>
  );
}
