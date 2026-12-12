// @vitest-environment jsdom
import { describe, expect, it } from "vitest";

import { initialVoiceState, voiceTransition, type VoiceState } from "../voiceLoop";

const listening = initialVoiceState();

function confirming(text = "run the tests"): VoiceState {
  return voiceTransition(listening, { kind: "heard", text, final: true }).state;
}

describe("voiceTransition", () => {
  it("keeps interim speech in the overlay without asking to send", () => {
    const { state, actions } = voiceTransition(listening, { kind: "heard", text: "run", final: false });
    expect(state).toMatchObject({ phase: "listening", heard: "run" });
    expect(actions).toEqual([]);
  });

  it("stops listening and asks for confirmation on final speech", () => {
    const { state, actions } = voiceTransition(listening, { kind: "heard", text: " run the tests ", final: true });
    expect(state).toMatchObject({ phase: "confirming", candidate: "run the tests" });
    expect(actions).toEqual([{ kind: "stop-listening" }]);
  });

  it("ignores a final result with no words", () => {
    const { state, actions } = voiceTransition(listening, { kind: "heard", text: "  ", final: true });
    expect(state.phase).toBe("listening");
    expect(actions).toEqual([]);
  });

  it("sends the confirmed text once and waits", () => {
    const { state, actions } = voiceTransition(confirming(), { kind: "confirm" });
    expect(state).toMatchObject({ phase: "waiting", candidate: null });
    expect(actions).toEqual([{ kind: "stop-listening" }, { kind: "send", text: "run the tests" }]);
  });

  it("keeps listening with a pending command while auto-sending", () => {
    const { state, actions } = voiceTransition(
      listening,
      { kind: "heard", text: "run the tests", final: true },
      { autoSend: true },
    );
    expect(state).toMatchObject({ phase: "listening", candidate: "run the tests" });
    expect(actions).toEqual([]);
  });

  it("sends as soon as auto-send hears the speaker stop", () => {
    const pending = voiceTransition(
      listening,
      { kind: "heard", text: "run the tests", final: true },
      { autoSend: true },
    ).state;
    const { state, actions } = voiceTransition(pending, { kind: "settle" }, { autoSend: true });
    expect(state).toMatchObject({ phase: "waiting", candidate: null });
    expect(actions).toEqual([{ kind: "stop-listening" }, { kind: "send", text: "run the tests" }]);
  });

  it("falls back to confirmation when auto-send was turned off", () => {
    const pending = voiceTransition(
      listening,
      { kind: "heard", text: "run the tests", final: true },
      { autoSend: true },
    ).state;
    const { state, actions } = voiceTransition(pending, { kind: "settle" }, { autoSend: false });
    expect(state).toMatchObject({ phase: "confirming", candidate: "run the tests" });
    expect(actions).toEqual([{ kind: "stop-listening" }]);
  });

  it("settles with nothing to send without leaving the loop", () => {
    expect(voiceTransition(listening, { kind: "settle" }, { autoSend: true })).toEqual({
      state: listening,
      actions: [],
    });
  });

  it("cannot confirm without a candidate", () => {
    expect(voiceTransition(listening, { kind: "confirm" })).toEqual({ state: listening, actions: [] });
  });

  it("retries listening when the command is discarded", () => {
    const { state, actions } = voiceTransition(confirming(), { kind: "discard" });
    expect(state.phase).toBe("listening");
    expect(actions).toEqual([{ kind: "start-listening" }]);
  });

  it("speaks the filtered reply when the turn ends", () => {
    const waiting = voiceTransition(confirming(), { kind: "confirm" }).state;
    const { state, actions } = voiceTransition(waiting, {
      kind: "turn-ended",
      reply: "```\ncargo test\n```\nAll **32** tests pass.",
    });
    expect(state.phase).toBe("speaking");
    expect(actions).toEqual([{ kind: "speak", chunks: ["Code omitted. All 32 tests pass."] }]);
  });

  it("goes back to listening when the turn produced nothing to say", () => {
    const waiting = voiceTransition(confirming(), { kind: "confirm" }).state;
    const { state, actions } = voiceTransition(waiting, { kind: "turn-ended", reply: null });
    expect(state.phase).toBe("listening");
    expect(actions).toEqual([{ kind: "start-listening" }]);
  });

  it("re-arms listening after speaking", () => {
    const speaking = voiceTransition(voiceTransition(confirming(), { kind: "confirm" }).state, {
      kind: "turn-ended",
      reply: "Done.",
    }).state;
    const { state, actions } = voiceTransition(speaking, { kind: "speech-finished" });
    expect(state.phase).toBe("listening");
    expect(actions).toEqual([{ kind: "start-listening" }]);
  });

  it("stops both audio paths on end", () => {
    const { state, actions } = voiceTransition(confirming(), { kind: "end" });
    expect(state.phase).toBe("ended");
    expect(actions).toEqual([{ kind: "stop-listening" }, { kind: "stop-speaking" }]);
  });

  it("ends on a failure and records why", () => {
    const { state, actions } = voiceTransition(listening, { kind: "error", message: "Microphone denied" });
    expect(state).toMatchObject({ phase: "ended", error: "Microphone denied" });
    expect(actions).toEqual([{ kind: "stop-listening" }, { kind: "stop-speaking" }]);
  });

  it("ignores turn updates outside the waiting phase", () => {
    expect(voiceTransition(listening, { kind: "turn-ended", reply: "Done." })).toEqual({
      state: listening,
      actions: [],
    });
  });
});
