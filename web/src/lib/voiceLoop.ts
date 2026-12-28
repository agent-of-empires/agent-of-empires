// The hands-free call loop: listen, send, wait, speak, listen again. Kept pure so
// the awkward parts (overlapping speech, empty replies, a failed send) are
// decided in one place and tested without a microphone.

import { spokenReply } from "./voiceScript";

export type VoicePhase = "listening" | "confirming" | "waiting" | "speaking" | "ended";

export interface VoiceState {
  phase: VoicePhase;
  /** Live partial transcript while listening. */
  heard: string;
  /** Recognized command waiting for a yes or a tap. */
  candidate: string | null;
  /** Why the loop stopped, when it stopped on a failure. */
  error: string | null;
}

export interface VoiceOptions {
  /** Send the command as soon as the speaker pauses instead of asking for a tap. */
  autoSend: boolean;
}

const DEFAULT_OPTIONS: VoiceOptions = { autoSend: false };

export type VoiceEvent =
  | { kind: "heard"; text: string; final: boolean }
  /** The speaker went quiet, so whatever was recognized is the whole command. */
  | { kind: "settle" }
  /** Recognition ended on words the engine never finalized, so only a tap may send them. */
  | { kind: "unfinished" }
  | { kind: "confirm" }
  | { kind: "discard" }
  | { kind: "turn-ended"; reply: string | null }
  | { kind: "speech-finished" }
  | { kind: "error"; message: string }
  | { kind: "end" };

export type VoiceAction =
  | { kind: "start-listening" }
  | { kind: "stop-listening" }
  | { kind: "send"; text: string }
  | { kind: "speak"; chunks: string[] }
  | { kind: "stop-speaking" };

export function initialVoiceState(): VoiceState {
  return { phase: "listening", heard: "", candidate: null, error: null };
}

export function voiceTransition(
  state: VoiceState,
  event: VoiceEvent,
  options: VoiceOptions = DEFAULT_OPTIONS,
): { state: VoiceState; actions: VoiceAction[] } {
  if (event.kind === "end") {
    return {
      state: { ...state, phase: "ended", heard: "", candidate: null },
      actions: [{ kind: "stop-listening" }, { kind: "stop-speaking" }],
    };
  }
  if (event.kind === "error") {
    return {
      state: { phase: "ended", heard: "", candidate: null, error: event.message },
      actions: [{ kind: "stop-listening" }, { kind: "stop-speaking" }],
    };
  }

  switch (event.kind) {
    case "heard": {
      if (state.phase !== "listening") return { state, actions: [] };
      const text = event.text.trim();
      if (!event.final) return { state: { ...state, heard: text }, actions: [] };
      if (!text) return { state: { ...state, heard: "" }, actions: [] };
      if (options.autoSend) {
        // A final result can arrive mid-sentence, so the caller settles on silence.
        return { state: { ...state, heard: text, candidate: text, error: null }, actions: [] };
      }
      return {
        state: { phase: "confirming", heard: text, candidate: text, error: null },
        actions: [{ kind: "stop-listening" }],
      };
    }
    case "settle": {
      // Only reachable while auto-sending: recognition holds the phase open.
      if (state.phase !== "listening" || !state.candidate) return { state, actions: [] };
      const text = state.candidate;
      if (!options.autoSend) {
        return {
          state: { phase: "confirming", heard: text, candidate: text, error: null },
          actions: [{ kind: "stop-listening" }],
        };
      }
      return {
        state: { phase: "waiting", heard: "", candidate: null, error: null },
        actions: [{ kind: "stop-listening" }, { kind: "send", text }],
      };
    }
    case "unfinished": {
      if (state.phase !== "listening" || !state.heard) return { state, actions: [] };
      return {
        state: { phase: "confirming", heard: state.heard, candidate: state.heard, error: null },
        actions: [{ kind: "stop-listening" }],
      };
    }
    case "confirm": {
      if (state.phase !== "confirming" || !state.candidate) return { state, actions: [] };
      const text = state.candidate;
      return {
        state: { phase: "waiting", heard: "", candidate: null, error: null },
        actions: [{ kind: "stop-listening" }, { kind: "send", text }],
      };
    }
    case "discard": {
      if (state.phase !== "confirming") return { state, actions: [] };
      return {
        state: { phase: "listening", heard: "", candidate: null, error: null },
        actions: [{ kind: "start-listening" }],
      };
    }
    case "turn-ended": {
      if (state.phase !== "waiting") return { state, actions: [] };
      const chunks = event.reply ? spokenReply(event.reply) : [];
      if (chunks.length === 0) {
        return {
          state: { phase: "listening", heard: "", candidate: null, error: null },
          actions: [{ kind: "start-listening" }],
        };
      }
      return {
        state: { phase: "speaking", heard: "", candidate: null, error: null },
        actions: [{ kind: "speak", chunks }],
      };
    }
    case "speech-finished": {
      if (state.phase !== "speaking") return { state, actions: [] };
      return {
        state: { phase: "listening", heard: "", candidate: null, error: null },
        actions: [{ kind: "start-listening" }],
      };
    }
  }
}
