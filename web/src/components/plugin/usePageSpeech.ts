import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { useDictation, type Dictation } from "../../hooks/useDictation";
import { BridgeRefusal, type PageStrip } from "../../lib/pluginBridge";
import { microphoneInUse } from "../../lib/speechRecorder";
import type { PageDictationRow } from "./PageDictation";

/** The `speech` push: how the page's recording stands, with all its text so far. */
export interface PageSpeech {
  id: number;
  /** "done" also ends a failed one, with its draft, once the user closes it or may no longer dictate. */
  state: "opening" | "recording" | "finishing" | "done" | "cancelled" | "failed";
  text: string;
  /** So many characters of `text` will hardly change any more. */
  settled: number;
  /** With `done`: the user pressed the row's arrow, so the page sends its field now. */
  send?: true;
}

/** What a page may ask of its recording. */
export interface PageSpeechCalls {
  start: (hints: string[], sends: boolean) => number;
  /** Where the page keeps room for the row, or null while that is out of sight. */
  place: (id: number, strip: PageStrip | null) => void;
  stop: (id: number) => void;
  cancel: (id: number) => void;
}

/** Each start brings its own. */
const NO_HINTS: string[] = [];
const RUNNING = { opening: "opening", listening: "recording", finishing: "finishing" } as const;

const settledOf = ({ text }: Pick<Dictation, "text">, heard: string) => Math.min(text?.settled ?? 0, heard.length);

/**
 * Records for a plugin page, which gets the text and never the sound. The dictation writes into a box of its own here,
 * and `push` carries each change of it to the page. `row` is for `PageDictation`, which draws the recording.
 */
export function usePageSpeech({
  enabled,
  hidden,
  push,
}: {
  enabled: boolean;
  /** The page, and with it Stop and Cancel, is out of sight: a recording then stops and keeps its words. */
  hidden: boolean;
  push: (speech: PageSpeech) => void;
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
  /** The page was told that it failed. */
  const failed = useRef(false);
  const row = useRef<PageDictationRow>(null);
  const [sends, setSends] = useState(false);
  /** Grows as the page cancels: controls whose arrow was pressed then go, and say that nothing was sent. */
  const [cancels, setCancels] = useState(0);
  /** The arrow was pressed, and the final text is in. */
  const sent = useRef(false);
  const latest = useRef(dictation);
  const allowed = useRef(enabled);
  const unseen = useRef(hidden);
  const send = useRef(push);
  useLayoutEffect(() => {
    latest.current = dictation;
    allowed.current = enabled;
    unseen.current = hidden;
    send.current = push;
  });

  // A call can come before the last one has rendered, so these go by `run`, `failed` and the phase as of now.
  const [calls] = useState(() => {
    let lastId = 0;
    const drop = () => {
      run.current = null;
      latest.current.cancel();
      latest.current.sent();
      // After Try again the draft is back; a cancelled recording leaves the page nothing.
      heard.current = "";
    };
    const cancel = (id: number) => {
      // A failed one ended for the page already; this lets go of its sound.
      const ended = failed.current && !latest.current.running();
      drop();
      setCancels((n) => n + 1);
      // Said here, since a start taken back at once leaves nothing to render.
      if (!ended) send.current({ id, state: "cancelled", text: "", settled: 0 });
    };
    return {
      start: (words: string[], sends: boolean) => {
        // The bridge checks the installed plugin; this document may be an older one.
        if (!allowed.current) throw new BridgeRefusal("capability_denied", "Reload the page to dictate.");
        if (unseen.current) throw new BridgeRefusal("failed", "The page is hidden.");
        if (latest.current.setupOpen)
          throw new BridgeRefusal("busy", "The dashboard's form for a Speech server is open.");
        if ((run.current !== null && !failed.current) || latest.current.running() || microphoneInUse())
          throw new BridgeRefusal("busy", "A recording is already running.");
        heard.current = "";
        run.current = lastId += 1;
        failed.current = false;
        sent.current = false;
        setSends(sends);
        row.current?.place(undefined);
        latest.current.start(words);
        return lastId;
      },
      place: (id: number, strip: PageStrip | null) => {
        if (id === run.current) row.current?.place(strip);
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
      /** The user closed what failed: the page keeps its draft, and the room for the row can go. */
      dismiss: () => {
        const id = run.current;
        const said = { text: heard.current, settled: settledOf(latest.current, heard.current) };
        if (id === null) return;
        drop();
        send.current({ id, state: "done", ...said });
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

  const { phase, text, problem, setupOpen, final } = dictation;
  // After the row's own effects, which say in `sent` whether the arrow ended it.
  useEffect(() => {
    const id = run.current;
    if (id === null) return;
    const said = { id, text: heard.current, settled: settledOf({ text }, heard.current) };
    if (phase !== "idle") {
      failed.current = false;
      return send.current({ ...said, state: RUNNING[phase] });
    }
    if (problem) {
      failed.current = true;
      return send.current({ ...said, state: "failed" });
    }
    run.current = null;
    if ((final.current && said.text) || failed.current)
      return send.current({ ...said, state: "done", ...(sent.current && { send: true }) });
    // Cancelled, no longer allowed, or never begun because the setup form opened instead.
    send.current({ id, state: "cancelled", text: "", settled: 0 });
  }, [phase, text, problem, setupOpen, final]);

  return {
    calls,
    dictation,
    offered: enabled && dictation.offered,
    row: {
      ref: row,
      cancels,
      onSend: sends ? () => void (sent.current = true) : undefined,
      onDismiss: calls.dismiss,
    },
  };
}
