// @vitest-environment jsdom
import { describe, expect, it } from "vitest";

import { initialVoiceState, voiceTransition, type VoiceState } from "../voiceLoop";

const listening = initialVoiceState();

function confirming(text = "run the tests"): VoiceState {
  return voiceTransition(listening, { kind: "heard", text, final: true }).state;
}

describe("voiceTransition", () => {
  it("sends the confirmed text once and waits", () => {
    const { state, actions } = voiceTransition(confirming(), { kind: "confirm" });
    expect(state).toMatchObject({ phase: "waiting", candidate: null });
    expect(actions).toEqual([{ kind: "stop-listening" }, { kind: "send", text: "run the tests" }]);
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

  it("speaks the filtered reply when the turn ends", () => {
    const waiting = voiceTransition(confirming(), { kind: "confirm" }).state;
    const { state, actions } = voiceTransition(waiting, {
      kind: "turn-ended",
      reply: "```\ncargo test\n```\nAll **32** tests pass.",
    });
    expect(state.phase).toBe("speaking");
    expect(actions).toEqual([{ kind: "speak", chunks: ["Code omitted. All 32 tests pass."] }]);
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
});
