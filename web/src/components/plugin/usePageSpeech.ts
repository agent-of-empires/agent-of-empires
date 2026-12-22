import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { useDictation } from "../../hooks/useDictation";
import { BridgeRefusal } from "../../lib/pluginBridge";
import { microphoneInUse } from "../../lib/speechRecorder";
import { BAR_MS, barCount, barHeight } from "../../lib/waveform";

/** The `speech` push: how the page's recording stands, with all its text so far. */
export interface PageSpeech {
  id: number;
  state: "opening" | "recording" | "finishing" | "done" | "cancelled" | "failed";
  text: string;
  /** So many characters of `text` will hardly change any more. */
  settled: number;
  /** Nothing at all was heard for the first seconds, or the opening takes long. */
  silent?: boolean;
  /** Why it failed, and whether `speech.retry` can still help. */
  message?: string;
  retry?: boolean;
}

/** The `speechLevel` push: how loud the last moment was, 0 to 1, for the page to draw. */
export interface PageSpeechLevel {
  id: number;
  level: number;
}

/** What a page may ask of its recording. */
export interface PageSpeechCalls {
  start: (hints: string[]) => number;
  stop: (id: number) => void;
  cancel: (id: number) => void;
  retry: (id: number) => void;
}

/** Each start brings its own. */
const NO_HINTS: string[] = [];
const RUNNING = { opening: "opening", listening: "recording", finishing: "finishing" } as const;

/**
 * Records for a plugin page, which gets the text and never the sound. The dictation writes into a box of its own here,
 * and `push` carries each change of it to the page, which draws the recording itself.
 */
export function usePageSpeech({
  enabled,
  hidden,
  push,
  pushLevel,
}: {
  enabled: boolean;
  /** The page, and with it Stop and Cancel, is out of sight: a recording then stops and keeps its words. */
  hidden: boolean;
  push: (speech: PageSpeech) => void;
  pushLevel: (level: PageSpeechLevel) => void;
}) {
  const heard = useRef("");
  const dictation = useDictation(
    {
      read: () => ({ text: heard.current, start: heard.current.length, end: heard.current.length }),
      write: (text) => {
        heard.current = text;
      },
    },
    { hints: NO_HINTS, enabled },
  );
  /** The page's recording, until its text is final or it is cancelled. */
  const run = useRef<number | null>(null);
  /** The failure the page was last told of. */
  const failed = useRef<PageSpeech | null>(null);
  const latest = useRef(dictation);
  const allowed = useRef(enabled);
  const unseen = useRef(hidden);
  const send = useRef(push);
  const sendLevel = useRef(pushLevel);
  useLayoutEffect(() => {
    latest.current = dictation;
    allowed.current = enabled;
    unseen.current = hidden;
    send.current = push;
    sendLevel.current = pushLevel;
  });

  // A call can come before the last one has rendered, so these go by `run`, `failed` and the phase as of now.
  const [calls] = useState(() => {
    let lastId = 0;
    const drop = () => {
      run.current = null;
      latest.current.cancel();
      // After Try again the draft is back; a cancelled recording leaves the page nothing.
      heard.current = "";
    };
    const cancel = (id: number) => {
      // A failed one ended for the page already; this lets go of its sound.
      const ended = !!failed.current && !latest.current.running();
      drop();
      // Said here, since a start taken back at once leaves nothing to render.
      if (!ended) send.current({ id, state: "cancelled", text: "", settled: 0 });
    };
    const mayRecord = () => {
      if (unseen.current) throw new BridgeRefusal("failed", "The page is hidden.");
      if (latest.current.setupOpen)
        throw new BridgeRefusal("busy", "The dashboard's form for a Speech server is open.");
      if ((run.current !== null && !failed.current) || latest.current.running() || microphoneInUse())
        throw new BridgeRefusal("busy", "A recording is already running.");
    };
    return {
      start: (words: string[]) => {
        // The bridge checks the installed plugin; this document may be an older one.
        if (!allowed.current) throw new BridgeRefusal("capability_denied", "Reload the page to dictate.");
        mayRecord();
        heard.current = "";
        run.current = lastId += 1;
        failed.current = null;
        latest.current.start(words);
        return lastId;
      },
      stop: (id: number) => {
        if (id !== run.current) return;
        const phase = latest.current.current();
        if (phase === "listening") latest.current.stop();
        else if (phase === "opening") cancel(id);
      },
      cancel: (id: number) => {
        if (id === run.current) cancel(id);
      },
      retry: (id: number) => {
        if (id !== run.current || latest.current.running() || !latest.current.problem?.retry) {
          throw new BridgeRefusal("failed", "There is no recording to try again.");
        }
        if (latest.current.problem.anew) mayRecord();
        failed.current = null;
        latest.current.retry();
      },
      /** The page is gone: its recording ends unheard. */
      drop: () => {
        if (run.current !== null) drop();
      },
    };
  });

  useEffect(() => {
    // Browser Back can bring a maximized session up too, with no handler to do this in.
    // eslint-disable-next-line react-you-might-not-need-an-effect/no-event-handler
    if (hidden && run.current !== null) calls.stop(run.current);
  }, [hidden, calls]);

  const { phase, text, problem, setupOpen, silent, levels, final } = dictation;
  useEffect(() => {
    const id = run.current;
    if (id === null) return;
    const said = { id, text: heard.current, settled: Math.min(text?.settled ?? 0, heard.current.length) };
    if (phase !== "idle") {
      failed.current = null;
      return send.current({ ...said, state: RUNNING[phase], ...(silent && phase !== "finishing" && { silent }) });
    }
    if (problem) {
      failed.current = { ...said, state: "failed", message: problem.text, retry: problem.retry };
      return send.current(failed.current);
    }
    run.current = null;
    if (final.current && said.text) return send.current({ ...said, state: "done" });
    // A failed one no longer allowed keeps its draft, but its sound is gone.
    if (failed.current) return send.current({ ...failed.current, retry: false });
    // Cancelled, no longer allowed, or never begun because the setup form opened instead.
    send.current({ id, state: "cancelled", text: "", settled: 0 });
  }, [phase, text, problem, setupOpen, silent, final]);

  useEffect(() => {
    const id = run.current;
    if (phase !== "listening" || id === null) return;
    let sent = 0;
    const timer = setInterval(() => {
      const all = levels.current;
      for (; sent < barCount(all); sent++) sendLevel.current({ id, level: barHeight(all, sent) });
    }, BAR_MS);
    return () => clearInterval(timer);
  }, [phase, levels]);

  return { calls, dictation, offered: enabled && dictation.offered };
}
