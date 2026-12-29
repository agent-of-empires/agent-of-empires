import { useEffect, useEffectEvent, useRef, useState } from "react";
import { fetchSpeech, sendSpeechFixes, type SpeechStatus, type SpeechText } from "../lib/api";
import { dictate, fixesIn, NOTHING_DICTATED } from "../lib/speechFixes";
import { microphoneInUse, NoSound, startRecorder, type Recorder } from "../lib/speechRecorder";

/** The text box the words go into. */
export interface DictationBox {
  read: () => { text: string; start: number; end: number };
  write: (text: string, caret: number) => void;
}

const STATUS = {
  idle: null,
  opening: "Opening the microphone",
  listening: "Listening",
  finishing: "Finishing the text",
} as const;

const NOTHING_HEARD = "Nothing heard. Is the right microphone chosen?";

/** The box's text, split around the words dictation put there. */
interface Placed {
  before: string;
  draft: string;
  after: string;
}
/** The same for the eye: so much of the draft will hardly change any more. */
export interface LiveText extends Placed {
  settled: number;
}
const whole = ({ before, draft, after }: Placed) => before + draft + after;

/**
 * Writes what the user says into `box` at the caret; sending is the caller's. While `busy` the box must not be sent,
 * since the final text still replaces the draft.
 */
export function useDictation(
  box: DictationBox,
  { hints, enabled, scope = null }: { hints: string[]; enabled: boolean; scope?: string | null },
) {
  const [phase, setPhase] = useState<keyof typeof STATUS>("idle");
  // The phase as of now, for callbacks that outlive the render they came from.
  const now = useRef<keyof typeof STATUS>("idle");
  const enter = (next: keyof typeof STATUS) => {
    now.current = next;
    setPhase(next);
  };
  /** `anew`: there is no sound to send again, so Try again records. */
  const [problem, setProblem] = useState<{ text: string; retry: boolean; anew?: boolean } | null>(null);
  // Unknown counts as set up, so the first tap records at once; the Daemon's refusal then opens the form.
  const [configured, setConfigured] = useState(true);
  const [setupOpen, setSetupOpen] = useState(false);
  const [offered, setOffered] = useState(true);
  const [silent, setSilent] = useState(false);
  const [text, setText] = useState<LiveText | null>(null);
  const recorder = useRef<Recorder | null>(null);
  const levels = useRef<readonly number[]>([]);
  const opening = useRef<AbortController | null>(null);
  const transcribe = useRef<(() => Promise<SpeechText>) | null>(null);
  const placed = useRef<Placed>({ before: "", draft: "", after: "" });
  // The recording or final text still waited for. Anything that answers for an earlier one is dropped.
  const attempt = useRef<object | null>(null);
  /** It failed without a sound, and Try again would record: its words are still to come, for `unfinished`. */
  const unheard = useRef(false);
  const final = useRef(false);
  /** Its box is going, and the final text still comes. */
  const left = useRef(false);
  /** The hints of the last start, for another one. */
  const wanted = useRef(hints);
  /** Unset while fixes are not noticed: with a cloud provider, or switched off in Settings. */
  const phrases = useRef<string[] | null>(null);
  /** What dictation wrote into this text, to notice at Send what the user fixed. */
  const dictated = useRef(NOTHING_DICTATED);
  /** What cancel brings back. */
  const original = useRef({ text: "", caret: 0 });

  /** The reads of the status so far, and the newest whose answer counted. An older one says nothing any more. */
  const reads = useRef({ asked: 0, counted: 0 });
  const readsAreOld = () => {
    reads.current.counted = reads.current.asked;
  };
  const learn = (status: SpeechStatus | "refused" | null, read: number) => {
    if (!status || read <= reads.current.counted) return;
    reads.current.counted = read;
    if (status === "refused") return setOffered(false);
    setConfigured(!!status.connection);
    // Opened by a tap that came before this answer.
    if (status.connection) setSetupOpen(false);
  };
  const look = () => {
    const read = ++reads.current.asked;
    return fetchSpeech().then((status) => {
      learn(status, read);
      return status;
    });
  };
  /** Another tab may have changed the Speech server since, so each recording asks. */
  const policy = async () => {
    const status = await look();
    if (!status) return null;
    const connection = status === "refused" ? null : status.connection;
    const suggestions = status === "refused" ? null : status.suggestions;
    phrases.current = suggestions?.on ? suggestions.phrases : null;
    return { provider: connection?.provider ?? "none", live: !!connection?.live_drafts };
  };

  /** Lets go of the recording once nothing can still use it. */
  const forget = () => {
    transcribe.current = null;
    recorder.current = null;
    unheard.current = false;
  };
  /** Drops the recording, its final text and Try again: a cancelled recording cannot be finished. */
  const drop = () => {
    if (left.current) return;
    attempt.current = null;
    opening.current?.abort();
    recorder.current?.cancel();
    forget();
    dictated.current = NOTHING_DICTATED;
    setProblem(null);
    enter("idle");
  };
  useEffect(() => {
    if (!enabled) return;
    void look();
    return drop;
  }, [enabled]);
  // Speech may have been set up elsewhere meanwhile: in another tab, or in the phone app's own settings.
  const lookAgain = useEffectEvent(() => void look());
  useEffect(() => {
    if (!enabled || configured) return;
    const again = () => lookAgain();
    window.addEventListener("focus", again);
    return () => window.removeEventListener("focus", again);
  }, [enabled, configured]);
  // `scope` names the text being written into; another one drops the recording.
  useEffect(() => drop, [scope]);

  const anchor = () => {
    const { text, start, end } = box.read();
    placed.current = { before: text.slice(0, start), draft: text.slice(start, end), after: text.slice(end) };
  };
  const show = (settled = placed.current.draft.length) => {
    const { before, draft } = placed.current;
    box.write(whole(placed.current), before.length + draft.length);
    setText({ ...placed.current, settled });
  };
  const put = (spoken: string, settled?: number) => {
    // Changed by someone else meanwhile: the words go to the caret instead of undoing that.
    if (box.read().text !== whole(placed.current)) anchor();
    const { before, after } = placed.current;
    placed.current = {
      before: before && !/\s$/.test(before) ? `${before} ` : before,
      draft: spoken,
      after: /^[\p{L}\p{N}]/u.test(after) ? ` ${after}` : after,
    };
    show(settled);
  };
  const accepts = (text: string) => {
    const { before, draft, after } = placed.current;
    if (text === whole(placed.current)) return true;
    if (phase !== "idle") {
      show();
      return false;
    }
    // What is typed into an emptied box is a new text, no fix of the old one.
    if (!text.trim()) dictated.current = NOTHING_DICTATED;
    if (!problem?.retry || !draft) return true;
    if (text.startsWith(before + draft)) placed.current.after = text.slice(before.length + draft.length);
    else if (text.endsWith(draft + after)) placed.current.before = text.slice(0, -(draft + after).length);
    else {
      forget();
      setProblem(null);
    }
    return true;
  };

  const finish = async () => {
    if (!transcribe.current) return;
    setProblem(null);
    enter("finishing");
    const mine = (attempt.current = {});
    const result = await transcribe.current();
    if (attempt.current !== mine) return;
    // First, as writing into the box can render at once: with "idle" the text is in.
    if (result.ok && result.text) {
      put(result.text);
      const { before, draft, after } = placed.current;
      if (phrases.current) dictated.current = dictate(dictated.current, before, draft, after);
      final.current = true;
    }
    enter("idle");
    if (!result.ok) {
      if (result.code === "speech_not_configured") {
        readsAreOld();
        setConfigured(false);
        setSetupOpen(true);
      }
      setProblem({ text: result.message ?? "Could not reach the Daemon.", retry: true });
      return;
    }
    forget();
    if (!result.text) setProblem({ text: NOTHING_HEARD, retry: false });
  };

  const cancel = () => {
    attempt.current = null;
    opening.current?.abort();
    recorder.current?.cancel();
    forget();
    if (box.read().text === whole(placed.current)) box.write(original.current.text, original.current.caret);
    enter("idle");
  };

  const stop = (byItself = false) => {
    // It can end by itself just before a press.
    if (now.current === "idle" || now.current === "finishing") return;
    // The recorder stays until the final text is in, so a cancel meanwhile still stops it sending.
    transcribe.current = recorder.current?.stop() ?? null;
    if (transcribe.current) return void finish();
    forget();
    unheard.current = byItself;
    enter("idle");
    setProblem({ text: NOTHING_HEARD, retry: true, anew: true });
  };

  const start = async (words: string[]) => {
    wanted.current = words;
    setProblem(null);
    enter("opening");
    setSilent(false);
    levels.current = [];
    final.current = false;
    anchor();
    original.current = { text: whole(placed.current), caret: placed.current.before.length };
    setText({ ...placed.current, settled: placed.current.draft.length });
    const mine = (attempt.current = {});
    const abort = (opening.current = new AbortController());
    try {
      const opened = await startRecorder(
        { hints: words, policy, signal: abort.signal },
        { onDraft: put, onSilent: setSilent, onEnded: () => stop(true) },
      );
      if (attempt.current !== mine) return opened.cancel();
      recorder.current = opened;
      levels.current = opened.levels;
      enter("listening");
    } catch (e) {
      if (attempt.current !== mine) return;
      enter("idle");
      const noSound = e instanceof NoSound;
      unheard.current = noSound;
      setProblem({ text: (e as Error).message, retry: noSound, anew: noSound });
    }
  };

  const begin = (words: string[]) => {
    // A failed recording must not go to the server connected now, nor a piece of it still being encoded.
    recorder.current?.cancel();
    forget();
    if (configured) return void start(words);
    setProblem(null);
    setSetupOpen(true);
  };

  return {
    phase,
    busy: phase !== "idle",
    /** False where the Daemon refuses speech to this Client. */
    offered,
    /** What it is doing, in words. */
    status: STATUS[phase],
    problem,
    setupOpen,
    /** The text as it grows, while `busy`. */
    text,
    /** Read on every frame, so it is no state. */
    levels,
    /** Nothing at all was heard for the first seconds. */
    silent,
    /** Whether the last recording's final text is in; `finishing` may never have rendered. */
    final,
    start: (words = hints) => begin(words),
    stop: () => stop(),
    /** Call it before the box goes: ends as Stop does, or tries again after a failure, and still writes the text. */
    leave: () => {
      stop();
      if (now.current === "idle") void finish();
      left.current = now.current === "finishing";
    },
    /** Ends it and puts the text back as it was before. */
    cancel,
    retry: () => {
      if (problem?.anew) {
        // It keeps Try again for when the microphone is free.
        if (microphoneInUse()) return setProblem({ ...problem, text: "Another recording is still running." });
        return begin(wanted.current);
      }
      // An edit after a failure that wrote nothing left no draft to follow: the words then go to the caret.
      if (box.read().text !== whole(placed.current)) anchor();
      // Cancel then undoes only this try, not edits made since the first.
      const now = box.read();
      original.current = { text: now.text, caret: now.start };
      void finish();
    },
    /**
     * Call it with the text after each edit. False while busy, when the edit was taken back. `readOnly` would do that
     * too, but iOS can close the keyboard for it. After a failure it follows the draft, and Try again goes away once
     * the draft itself is edited.
     */
    accepts,
    /** The phase as of now. This and the next three also work in a callback an older render made. */
    current: () => now.current,
    /** `busy` as of now. */
    running: () => now.current !== "idle",
    /** The latest recording or try, for `unfinished`. */
    latest: () => attempt.current,
    /** Whether there are words still to come: one is under way, or failed since `latest` and can be tried again. */
    unfinished: (latest: object | null) =>
      now.current !== "idle" || ((!!transcribe.current || unheard.current) && attempt.current !== latest),
    /** The text was sent: an old problem must not offer to write into the next one. Fixes in the text that
     *  was `accepted` count, and one that came back (null) can still be sent with them. */
    sent: (text = "", accepted: Promise<string | null> = Promise.resolve(text)) => {
      const [before, known] = [dictated.current, phrases.current];
      void accepted.then((taken) => {
        const fixes = taken !== null && known ? fixesIn(before, taken, known) : [];
        if (fixes.length) void sendSpeechFixes(fixes);
        if (taken === null && !dictated.current.length && box.read().text.trim() === text.trim())
          dictated.current = before;
      });
      dictated.current = NOTHING_DICTATED;
      transcribe.current = null;
      unheard.current = false;
      setProblem(null);
    },
    closeSetup: (connected: boolean) => {
      setSetupOpen(false);
      if (connected) {
        readsAreOld();
        setConfigured(true);
      }
      void look();
    },
  };
}

export type Dictation = ReturnType<typeof useDictation>;
