import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { flushSync } from "react-dom";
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
  /** Nothing at all was heard for the first seconds. */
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

const RUNNING = { opening: "opening", listening: "recording", finishing: "finishing" } as const;

/**
 * Records for a plugin page, which gets the text and never the sound. The dictation writes into a box of its own here,
 * and `push` carries each change of it to the page, which draws the recording itself.
 */
export function usePageSpeech({
  enabled,
  push,
  pushLevel,
}: {
  enabled: boolean;
  push: (speech: PageSpeech) => void;
  pushLevel: (level: PageSpeechLevel) => void;
}) {
  const heard = useRef("");
  const [hints, setHints] = useState<string[]>([]);
  const dictation = useDictation(
    {
      read: () => ({ text: heard.current, start: heard.current.length, end: heard.current.length }),
      write: (text) => {
        heard.current = text;
      },
    },
    { hints, enabled },
  );
  /** The page's recording, until its text is final or it is cancelled. */
  const run = useRef<number | null>(null);
  const failed = useRef<PageSpeech | null>(null);
  /** Set until the start has rendered, so a second one right behind it is refused too. */
  const starting = useRef(false);
  const latest = useRef(dictation);
  const allowed = useRef(enabled);
  useLayoutEffect(() => {
    latest.current = dictation;
    allowed.current = enabled;
    starting.current = false;
  });

  const [calls] = useState(() => {
    let lastId = 0;
    const end = () => {
      latest.current.cancel();
      // After Try again the draft is back; a cancelled recording leaves the page nothing.
      heard.current = "";
    };
    const drop = () => {
      run.current = null;
      end();
    };
    return {
      start: (words: string[]) => {
        // The bridge checks the installed plugin; this document may be an older one.
        if (!allowed.current) throw new BridgeRefusal("capability_denied", "Reload the page to dictate.");
        if (latest.current.setupOpen)
          throw new BridgeRefusal("busy", "The dashboard's form for a Speech server is open.");
        if (latest.current.busy || starting.current || microphoneInUse())
          throw new BridgeRefusal("busy", "A recording is already running.");
        // Rendered now, since the dictation takes its words from the last render.
        flushSync(() => setHints(words));
        heard.current = "";
        run.current = lastId += 1;
        failed.current = null;
        starting.current = true;
        latest.current.start();
        return lastId;
      },
      stop: (id: number) => {
        if (id !== run.current) return;
        if (latest.current.phase === "listening") latest.current.stop();
        else if (latest.current.phase === "opening") end();
      },
      cancel: (id: number) => {
        if (id !== run.current) return;
        // A failed one ended for the page already; this lets go of its sound.
        if (latest.current.busy) end();
        else drop();
      },
      retry: (id: number) => {
        if (id !== run.current || !latest.current.problem?.retry) {
          throw new BridgeRefusal("failed", "There is no recording to try again.");
        }
        latest.current.retry();
      },
      /** The page is gone: its recording ends unheard. */
      drop: () => {
        if (run.current !== null) drop();
      },
    };
  });

  const { phase, text, problem, setupOpen, silent, levels, final } = dictation;
  const send = useRef(push);
  const sendLevel = useRef(pushLevel);
  useLayoutEffect(() => {
    send.current = push;
    sendLevel.current = pushLevel;
  });
  useEffect(() => {
    const id = run.current;
    if (id === null) return;
    const said = { id, text: heard.current, settled: Math.min(text?.settled ?? 0, heard.current.length) };
    if (phase !== "idle") {
      failed.current = null;
      return send.current({ ...said, state: RUNNING[phase], ...(silent && phase === "listening" && { silent }) });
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
