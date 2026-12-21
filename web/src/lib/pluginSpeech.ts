// Runs browser speech recognition, speech synthesis and the screen wake lock for a
// sandboxed plugin page. The page's iframe has an opaque origin, so the dashboard's
// top-level window owns the microphone permission and the wake lock instead.

import { holdScreenWakeLock, wakeLockSupported } from "./wakeLock";

export interface SpeechRecognitionResultLike {
  isFinal: boolean;
  0: { transcript: string };
}

export interface SpeechRecognitionEventLike {
  resultIndex: number;
  results: ArrayLike<SpeechRecognitionResultLike>;
}

export interface SpeechRecognitionErrorLike {
  error: string;
}

interface RecognitionLike {
  continuous: boolean;
  interimResults: boolean;
  lang: string;
  onresult: ((event: SpeechRecognitionEventLike) => void) | null;
  onerror: ((event: SpeechRecognitionErrorLike) => void) | null;
  onend: (() => void) | null;
  start(): void;
  stop(): void;
  abort(): void;
}

type RecognitionCtor = new () => RecognitionLike;

export interface SpeechStatus {
  supported: boolean;
  recognition: boolean;
  synthesis: boolean;
  wakeLock: boolean;
  secureContext: boolean;
}

export type SpeechEvent =
  | { type: "result"; resultIndex: number; results: Array<{ transcript: string; isFinal: boolean }>; }
  | { type: "error"; error: string }
  | { type: "end" };

export interface PluginSpeechHost {
  status(): SpeechStatus;
  start(lang?: string): void;
  stop(): void;
  abort(): void;
  speak(text: string, lang?: string, rate?: number): Promise<void>;
  cancel(): void;
  acquireWakeLock(): void;
  releaseWakeLock(): void;
  dispose(): void;
}

function recognitionCtor(): RecognitionCtor | null {
  const w = window as unknown as {
    SpeechRecognition?: RecognitionCtor;
    webkitSpeechRecognition?: RecognitionCtor;
  };
  return w.SpeechRecognition ?? w.webkitSpeechRecognition ?? null;
}

function synthesisAvailable(): boolean {
  return typeof window.speechSynthesis !== "undefined" && typeof window.SpeechSynthesisUtterance !== "undefined";
}

export function createPluginSpeechHost(emit: (event: SpeechEvent) => void): PluginSpeechHost {
  let recognition: RecognitionLike | null = null;
  let finishSpeech: (() => void) | null = null;
  let releaseWakeLock: (() => void) | null = null;

  const clearRecognition = () => {
    const current = recognition;
    recognition = null;
    if (current) {
      current.onresult = null;
      current.onerror = null;
      current.onend = null;
    }
    return current;
  };

  const status = (): SpeechStatus => {
    const secureContext = window.isSecureContext !== false;
    const recognitionSupported = recognitionCtor() !== null;
    return {
      supported: secureContext && recognitionSupported && synthesisAvailable(),
      recognition: recognitionSupported,
      synthesis: synthesisAvailable(),
      wakeLock: wakeLockSupported(),
      secureContext,
    };
  };

  return {
    status,

    start(lang?: string) {
      const Ctor = recognitionCtor();
      if (!Ctor) throw new Error("This browser does not provide Web Speech recognition.");
      if (window.isSecureContext === false) throw new Error("Speech recognition needs a secure (HTTPS) page.");
      // A new start replaces the previous session without reporting its end to the page.
      const previous = clearRecognition();
      if (previous) {
        try {
          previous.abort();
        } catch {
          // The old engine is already gone.
        }
      }
      const next = new Ctor();
      next.continuous = true;
      next.interimResults = true;
      next.lang = lang || navigator.language || document.documentElement.lang || "en-US";
      next.onresult = (event) => {
        if (recognition !== next) return;
        const results: Array<{ transcript: string; isFinal: boolean }> = [];
        for (let i = 0; i < event.results.length; i += 1) {
          const result = event.results[i];
          if (!result) continue;
          results.push({ transcript: result[0]?.transcript ?? "", isFinal: result.isFinal });
        }
        emit({ type: "result", resultIndex: event.resultIndex, results });
      };
      next.onerror = (event) => {
        if (recognition !== next) return;
        emit({ type: "error", error: event.error });
      };
      next.onend = () => {
        if (recognition !== next) return;
        recognition = null;
        emit({ type: "end" });
      };
      recognition = next;
      next.start();
    },

    stop() {
      try {
        recognition?.stop();
      } catch {
        // Not running.
      }
    },

    abort() {
      const current = clearRecognition();
      if (!current) return;
      try {
        current.abort();
      } catch {
        // Not running.
      }
    },

    speak(text: string, lang?: string, rate?: number): Promise<void> {
      if (!synthesisAvailable()) return Promise.resolve();
      const synth = window.speechSynthesis;
      synth.cancel();
      finishSpeech?.();
      const { promise, resolve } = Promise.withResolvers<void>();
      let done = false;
      const finish = () => {
        if (done) return;
        done = true;
        if (finishSpeech === finish) finishSpeech = null;
        resolve();
      };
      finishSpeech = finish;
      const utterance = new SpeechSynthesisUtterance(text);
      utterance.lang = lang || navigator.language || document.documentElement.lang || "en-US";
      utterance.rate = rate ?? 1.05;
      utterance.onend = finish;
      utterance.onerror = finish;
      synth.speak(utterance);
      return promise;
    },

    cancel() {
      window.speechSynthesis?.cancel();
      finishSpeech?.();
    },

    acquireWakeLock() {
      if (releaseWakeLock) return;
      releaseWakeLock = holdScreenWakeLock();
    },

    releaseWakeLock() {
      const release = releaseWakeLock;
      releaseWakeLock = null;
      release?.();
    },

    dispose() {
      const current = clearRecognition();
      if (current) {
        try {
          current.abort();
        } catch {
          // Already stopped.
        }
      }
      this.cancel();
      this.releaseWakeLock();
    },
  };
}
