// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { createPluginSpeechHost, type SpeechEvent } from "../pluginSpeech";

class FakeRecognition {
  continuous = false;
  interimResults = false;
  lang = "";
  onresult: ((event: unknown) => void) | null = null;
  onerror: ((event: { error: string }) => void) | null = null;
  onend: (() => void) | null = null;
  start = vi.fn();
  stop = vi.fn();
  abort = vi.fn();
}

class FakeUtterance {
  text: string;
  lang = "";
  rate = 1;
  onend: (() => void) | null = null;
  onerror: (() => void) | null = null;
  constructor(text: string) {
    this.text = text;
  }
}

function install() {
  const recognitions: FakeRecognition[] = [];
  class Recognition extends FakeRecognition {
    constructor() {
      super();
      recognitions.push(this);
    }
  }
  const utterances: FakeUtterance[] = [];
  const synth = {
    speak: vi.fn((u: FakeUtterance) => utterances.push(u)),
    cancel: vi.fn(),
  };
  const wakeRequest = vi.fn(async () => ({
    released: false,
    release: vi.fn(async () => {}),
    addEventListener: vi.fn(),
  }));
  Object.defineProperty(window, "isSecureContext", { value: true, configurable: true });
  Object.assign(window, {
    SpeechRecognition: Recognition,
    speechSynthesis: synth,
    SpeechSynthesisUtterance: FakeUtterance,
  });
  Object.defineProperty(navigator, "wakeLock", { value: { request: wakeRequest }, configurable: true });
  return { recognitions, utterances, synth, wakeRequest };
}

afterEach(() => {
  vi.restoreAllMocks();
  Reflect.deleteProperty(window, "SpeechRecognition");
  Reflect.deleteProperty(window, "speechSynthesis");
  Reflect.deleteProperty(window, "SpeechSynthesisUtterance");
  Reflect.deleteProperty(navigator, "wakeLock");
});

describe("createPluginSpeechHost", () => {
  it("reports status and forwards recognition events", () => {
    const { recognitions } = install();
    const events: SpeechEvent[] = [];
    const host = createPluginSpeechHost((e) => events.push(e));
    expect(host.status()).toMatchObject({ supported: true, recognition: true, synthesis: true, wakeLock: true });
    host.start("en-US");
    const rec = recognitions[0]!;
    expect(rec.lang).toBe("en-US");
    expect(rec.continuous).toBe(true);
    rec.onresult?.({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: "hello" } }] });
    rec.onerror?.({ error: "not-allowed" });
    host.stop();
    expect(rec.stop).toHaveBeenCalled();
    rec.onend?.();
    expect(events).toEqual([
      { type: "result", resultIndex: 0, results: [{ transcript: "hello", isFinal: true }] },
      { type: "error", error: "not-allowed" },
      { type: "end" },
    ]);
    host.start();
    host.dispose();
    expect(recognitions[1]!.abort).toHaveBeenCalled();
  });

  it("speaks, resolves on end or cancel, and holds the wake lock", async () => {
    const { utterances, synth, wakeRequest } = install();
    const host = createPluginSpeechHost(() => {});
    const done = host.speak("hello", "en-US", 1.2);
    expect(synth.speak).toHaveBeenCalledTimes(1);
    expect(utterances[0]).toMatchObject({ text: "hello", lang: "en-US", rate: 1.2 });
    utterances[0]!.onend?.();
    await expect(done).resolves.toBeUndefined();

    const cancelled = host.speak("second");
    host.cancel();
    await expect(cancelled).resolves.toBeUndefined();
    expect(synth.cancel).toHaveBeenCalled();

    host.acquireWakeLock();
    expect(wakeRequest).toHaveBeenCalledWith("screen");
    host.releaseWakeLock();
    host.dispose();
  });
});
