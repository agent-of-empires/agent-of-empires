// Voice mode for a structured session: a hands-free call loop over the browser's
// speech APIs. Speech is sent once the speaker pauses, and only the filtered
// prose of the finished turn is spoken.

import { useEffect, useRef, useState } from "react";
import { Check, Mic, Volume2, X } from "lucide-react";

import type { ActivityRow } from "../../lib/acpTypes";
import { initialVoiceState, voiceTransition, type VoiceAction, type VoiceEvent } from "../../lib/voiceLoop";
import { holdScreenWakeLock } from "../../lib/wakeLock";
import { latestAgentReply } from "../../lib/voiceScript";
import { usePersistedFlag } from "../usePersistedFlag";

const AUTO_SEND_FLAG = "aoe:voice-auto-send:v1";

// Speech engines finalize a phrase at every pause, so a short pause mid-sentence
// must not send; this waits for the speaker to actually stop.
const QUIET_MS = 1500;

interface SpeechResultLike {
  isFinal: boolean;
  0: { transcript: string };
}

interface SpeechResultEventLike {
  resultIndex: number;
  results: ArrayLike<SpeechResultLike>;
}

interface SpeechErrorLike {
  error: string;
}

interface SpeechRecognitionLike {
  continuous: boolean;
  interimResults: boolean;
  lang: string;
  onresult: ((event: SpeechResultEventLike) => void) | null;
  onerror: ((event: SpeechErrorLike) => void) | null;
  onend: (() => void) | null;
  start(): void;
  stop(): void;
  abort(): void;
}

type SpeechRecognitionCtor = new () => SpeechRecognitionLike;

function recognitionCtor(): SpeechRecognitionCtor | null {
  const w = window as unknown as {
    SpeechRecognition?: SpeechRecognitionCtor;
    webkitSpeechRecognition?: SpeechRecognitionCtor;
  };
  return w.SpeechRecognition ?? w.webkitSpeechRecognition ?? null;
}

function recognitionErrorCopy(error: string): string {
  switch (error) {
    case "not-allowed":
    case "service-not-allowed":
      return "Microphone access is blocked. Allow it in the browser settings and try again.";
    case "audio-capture":
      return "No microphone is available.";
    case "network":
      return "Speech recognition lost its network connection.";
    default:
      return `Speech recognition failed (${error}).`;
  }
}

function speechLanguage(): string {
  return document.documentElement.lang || navigator.language || "en-US";
}

interface Props {
  /** The transcript as it stands; the reply is read from it after the turn. */
  activity: ActivityRow[];
  turnActive: boolean;
  /** Why voice cannot start (offline, blocked, read-only), or null when it can. */
  disabledReason?: string | null;
  /** Sends the confirmed command through the same path as the composer. */
  onSend: (text: string) => void | Promise<void>;
  onClose: () => void;
}

const PHASE_COPY = {
  listening: "Listening. Speak, and it sends when you pause.",
  listeningManual: "Listening. Say what you need.",
  confirming: "Send this command?",
  waiting: "Waiting for the agent to finish the turn.",
  speaking: "Reading the answer.",
} as const;

export function VoiceMode({ activity, turnActive, disabledReason, onSend, onClose }: Props) {
  const [state, setState] = useState(initialVoiceState);
  const [autoSend, toggleAutoSend] = usePersistedFlag(AUTO_SEND_FLAG, true);
  const autoSendRef = useRef(autoSend);
  const stateRef = useRef(state);
  const recognitionRef = useRef<SpeechRecognitionLike | null>(null);
  const wantListeningRef = useRef(false);
  const speakingRef = useRef(false);
  const quietTimerRef = useRef<number | null>(null);
  const sentIndexRef = useRef(0);
  const sawTurnRef = useRef(false);
  const activityRef = useRef(activity);
  const applyRef = useRef<(event: VoiceEvent) => void>(() => {});
  const runActionRef = useRef<(action: VoiceAction) => void>(() => {});

  const disarmQuietTimer = () => {
    if (quietTimerRef.current !== null) {
      window.clearTimeout(quietTimerRef.current);
      quietTimerRef.current = null;
    }
  };

  const armQuietTimer = () => {
    disarmQuietTimer();
    if (!autoSendRef.current) return;
    quietTimerRef.current = window.setTimeout(() => {
      quietTimerRef.current = null;
      applyRef.current({ kind: "settle" });
    }, QUIET_MS);
  };

  const apply = (event: VoiceEvent) => {
    const { state: next, actions } = voiceTransition(stateRef.current, event, { autoSend: autoSendRef.current });
    stateRef.current = next;
    setState(next);
    for (const action of actions) runActionRef.current(action);
  };

  const stopSpeaking = () => {
    speakingRef.current = false;
    window.speechSynthesis?.cancel();
  };

  const speak = (chunks: string[]) => {
    if (!("speechSynthesis" in window) || typeof SpeechSynthesisUtterance === "undefined") {
      // Without playback the loop still moves on to the next command.
      applyRef.current({ kind: "speech-finished" });
      return;
    }
    speakingRef.current = true;
    const synth = window.speechSynthesis;
    const language = speechLanguage();
    const speakAt = (index: number) => {
      if (!speakingRef.current) return;
      const chunk = chunks[index];
      if (chunk === undefined) {
        speakingRef.current = false;
        applyRef.current({ kind: "speech-finished" });
        return;
      }
      const utterance = new SpeechSynthesisUtterance(chunk);
      utterance.lang = language;
      utterance.rate = 1.05;
      utterance.onend = () => speakAt(index + 1);
      // A failed chunk must not strand the loop before its last chunk.
      utterance.onerror = () => speakAt(index + 1);
      synth.speak(utterance);
    };
    speakAt(0);
  };

  const listen = () => {
    wantListeningRef.current = true;
    const Ctor = recognitionCtor();
    if (!Ctor) {
      applyRef.current({
        kind: "error",
        message: "Voice mode needs a browser with the Web Speech API, such as Chrome or Safari.",
      });
      return;
    }
    let recognition = recognitionRef.current;
    if (!recognition) {
      recognition = new Ctor();
      recognition.continuous = true;
      recognition.interimResults = true;
      recognition.lang = speechLanguage();
      recognition.onresult = (event) => {
        // A recognition session carries the whole utterance, so it is joined as a
        // whole; a pause mid-sentence must not truncate the command.
        let text = "";
        let settled = false;
        for (let i = 0; i < event.results.length; i += 1) {
          const result = event.results[i];
          if (!result) continue;
          text += result[0].transcript;
          if (result.isFinal) settled = true;
        }
        if (!text) return;
        applyRef.current({ kind: "heard", text, final: settled });
        armQuietTimer();
      };
      recognition.onerror = (event) => {
        // Silence and a deliberate stop are not failures.
        if (event.error === "no-speech" || event.error === "aborted") return;
        applyRef.current({ kind: "error", message: recognitionErrorCopy(event.error) });
      };
      recognition.onend = () => {
        if (wantListeningRef.current && stateRef.current.phase === "listening") {
          try {
            recognition?.start();
          } catch {
            // The engine can be mid-restart; the next end retries.
          }
        }
      };
      recognitionRef.current = recognition;
    }
    try {
      recognition.start();
    } catch {
      // Already listening.
    }
  };

  const runAction = (action: VoiceAction) => {
    switch (action.kind) {
      case "start-listening":
        listen();
        return;
      case "stop-listening":
        wantListeningRef.current = false;
        recognitionRef.current?.stop();
        return;
      case "send":
        sentIndexRef.current = activityRef.current.length;
        sawTurnRef.current = false;
        void Promise.resolve(onSend(action.text)).catch(() =>
          applyRef.current({ kind: "error", message: "Could not send the command. Check the session and try again." }),
        );
        return;
      case "speak":
        speak(action.chunks);
        return;
      case "stop-speaking":
        stopSpeaking();
        return;
    }
  };

  // Speech handlers outlive a render, so they read the latest callbacks from here.
  useEffect(() => {
    applyRef.current = apply;
    runActionRef.current = runAction;
    autoSendRef.current = autoSend;
  });

  useEffect(() => {
    activityRef.current = activity;
  }, [activity]);

  // A call keeps the screen on; the browser still drops the lock when the page
  // hides, so this is an unlock prompt, not a guarantee.
  useEffect(() => holdScreenWakeLock(), []);

  useEffect(() => {
    if (disabledReason) {
      applyRef.current({ kind: "error", message: disabledReason });
      return;
    }
    if (stateRef.current.phase === "listening") runActionRef.current({ kind: "start-listening" });
    return () => {
      wantListeningRef.current = false;
      disarmQuietTimer();
      recognitionRef.current?.abort();
      stopSpeaking();
    };
    // The loop runs for the life of the panel; only a reason change re-arms it.
  }, [disabledReason]);

  // The turn is over once a reply exists and the agent is idle again. The
  // transcript is a store owned by the daemon, not a local prop event, so the
  // only place it can be observed is an effect.
  /* eslint-disable react-you-might-not-need-an-effect/no-event-handler -- turn completion arrives from the daemon's transcript */
  useEffect(() => {
    if (state.phase !== "waiting") return;
    if (turnActive) {
      sawTurnRef.current = true;
      return;
    }
    const reply = latestAgentReply(activity, sentIndexRef.current);
    if (!sawTurnRef.current && reply === null) return;
    applyRef.current({ kind: "turn-ended", reply });
  }, [state.phase, turnActive, activity]);
  /* eslint-enable react-you-might-not-need-an-effect/no-event-handler */

  const end = () => {
    disarmQuietTimer();
    applyRef.current({ kind: "end" });
  };
  const close = () => {
    wantListeningRef.current = false;
    disarmQuietTimer();
    recognitionRef.current?.abort();
    stopSpeaking();
    onClose();
  };

  return (
    <div
      data-testid="voice-mode"
      role="region"
      aria-label="Voice mode"
      className="mx-4 mb-2 rounded-xl border border-surface-700 bg-surface-850 p-4"
    >
      <div className="flex items-center gap-2">
        <Mic className={`h-4 w-4 ${state.phase === "listening" ? "text-brand-400" : "text-text-dim"}`} />
        <span className="text-sm font-medium text-text-primary">Voice mode</span>
        <button
          type="button"
          onClick={close}
          aria-label="Close voice mode"
          title="Close voice mode"
          className="ml-auto inline-flex h-8 w-8 items-center justify-center rounded-md text-text-secondary hover:bg-surface-800 hover:text-text-primary"
        >
          <X className="h-4 w-4" />
        </button>
      </div>

      <div className="mt-2 text-xs md:text-meta text-text-secondary" aria-live="polite">
        {state.phase === "ended"
          ? (state.error ?? "Voice mode ended.")
          : state.phase === "confirming"
            ? PHASE_COPY.confirming
            : state.phase === "waiting"
              ? PHASE_COPY.waiting
              : state.phase === "speaking"
                ? PHASE_COPY.speaking
                : autoSend
                  ? PHASE_COPY.listening
                  : PHASE_COPY.listeningManual}
      </div>

      {(state.phase === "listening" || state.phase === "confirming") && (
        <label className="mt-2 flex w-fit items-center gap-2 text-xs md:text-meta text-text-dim">
          <input
            type="checkbox"
            checked={autoSend}
            onChange={toggleAutoSend}
            data-testid="voice-auto-send"
            className="h-3.5 w-3.5 accent-brand-500"
          />
          Send when I pause
        </label>
      )}

      {state.phase === "listening" && state.heard && (
        <div className="mt-1 text-sm text-text-dim" data-testid="voice-heard">
          {state.heard}
        </div>
      )}

      {state.phase === "confirming" && state.candidate && (
        <div
          data-testid="voice-candidate"
          className="mt-2 rounded-md border border-surface-700 bg-surface-900 px-3 py-2 text-sm text-text-primary"
        >
          {state.candidate}
        </div>
      )}

      {state.phase === "speaking" && (
        <div className="mt-2 flex justify-end">
          <button
            type="button"
            onClick={end}
            className="inline-flex h-8 items-center gap-1.5 rounded-md px-2 text-xs text-text-secondary hover:bg-surface-800 hover:text-text-primary"
          >
            <Volume2 className="h-3.5 w-3.5" />
            Stop
          </button>
        </div>
      )}

      <div className="mt-3 flex items-center justify-end gap-2">
        {(state.phase === "listening" || state.phase === "waiting") && (
          <button
            type="button"
            onClick={end}
            className="inline-flex h-9 items-center rounded-md border border-surface-700 px-3 text-xs md:text-meta text-text-secondary hover:bg-surface-800 hover:text-text-primary"
          >
            End
          </button>
        )}
        {state.phase === "confirming" && (
          <>
            <button
              type="button"
              onClick={() => applyRef.current({ kind: "discard" })}
              className="inline-flex h-9 items-center rounded-md border border-surface-700 px-3 text-xs md:text-meta text-text-secondary hover:bg-surface-800 hover:text-text-primary"
            >
              Say again
            </button>
            <button
              type="button"
              onClick={() => applyRef.current({ kind: "confirm" })}
              className="inline-flex h-9 items-center gap-1.5 rounded-md bg-brand-600 px-3 text-xs md:text-meta font-medium text-white hover:bg-brand-500"
            >
              <Check className="h-3.5 w-3.5" />
              Send
            </button>
          </>
        )}
        {state.phase === "ended" && (
          <button
            type="button"
            onClick={close}
            className="inline-flex h-9 items-center rounded-md border border-surface-700 px-3 text-xs md:text-meta text-text-secondary hover:bg-surface-800 hover:text-text-primary"
          >
            Close
          </button>
        )}
      </div>
    </div>
  );
}
