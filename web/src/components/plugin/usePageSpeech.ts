import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { flushSync } from "react-dom";
import { useDictation } from "../../hooks/useDictation";
import { BridgeRefusal } from "../../lib/pluginBridge";

/** The `speech` push: how the page's recording stands, with all its text so far. */
export interface PageSpeech {
  id: number;
  state: "opening" | "recording" | "finishing" | "done" | "cancelled" | "failed";
  text: string;
  /** So many characters of `text` will hardly change any more. */
  settled: number;
  /** Why it failed, and whether `speech.retry` can still help. */
  message?: string;
  retry?: boolean;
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
 * and `push` carries each change of it to the page.
 */
export function usePageSpeech({ enabled, push }: { enabled: boolean; push: (speech: PageSpeech) => void }) {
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
  const finishing = useRef(false);
  const latest = useRef(dictation);
  useLayoutEffect(() => {
    latest.current = dictation;
  });

  const [calls] = useState(() => {
    let last = 0;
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
        if (latest.current.busy) throw new BridgeRefusal("busy", "A recording is already running.");
        // Rendered now, since the dictation takes its words from the last render.
        flushSync(() => setHints(words));
        heard.current = "";
        run.current = last += 1;
        finishing.current = false;
        latest.current.start();
        return last;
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
      /** The user's own Cancel, in the dashboard's header. */
      end,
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

  const { phase, text, problem, setupOpen } = dictation;
  const send = useRef(push);
  useLayoutEffect(() => {
    send.current = push;
  });
  useEffect(() => {
    const id = run.current;
    if (id === null) return;
    const said = { id, text: heard.current, settled: Math.min(text?.settled ?? 0, heard.current.length) };
    if (phase !== "idle") {
      finishing.current = phase === "finishing";
      return send.current({ ...said, state: RUNNING[phase] });
    }
    if (problem) return send.current({ ...said, state: "failed", message: problem.text, retry: problem.retry });
    run.current = null;
    // Otherwise cancelled, no longer allowed, or never begun because the setup form opened instead.
    send.current(
      finishing.current && said.text ? { ...said, state: "done" } : { id, state: "cancelled", text: "", settled: 0 },
    );
  }, [phase, text, problem, setupOpen]);

  return { calls, dictation: { ...dictation, cancel: calls.end }, offered: enabled && dictation.offered };
}
