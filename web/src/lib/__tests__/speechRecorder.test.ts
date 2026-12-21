import { afterEach, expect, it, vi } from "vitest";
import { transcribeSpeech, type SpeechText } from "../api";
import { settledLength, startRecorder } from "../speechRecorder";

vi.mock("../api");

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

it("gives up on a sound input that never starts, and closes the microphone", async () => {
  vi.useFakeTimers();
  const track = { stop: vi.fn() };
  const close = vi.fn(async () => {});
  vi.stubGlobal("navigator", { mediaDevices: { getUserMedia: async () => ({ getTracks: () => [track] }) } });
  vi.stubGlobal(
    "AudioContext",
    class {
      audioWorklet = { addModule: async () => {} };
      resume = () => new Promise(() => {});
      close = close;
    },
  );
  const started = expect(
    startRecorder(
      { hints: [], live: () => false, signal: new AbortController().signal },
      { onDraft: () => {}, onEnded: () => {} },
    ),
  ).rejects.toThrow("The sound did not start.");
  await vi.advanceTimersByTimeAsync(3000);
  await started;
  expect(track.stop).toHaveBeenCalledOnce();
  expect(close).toHaveBeenCalledOnce();
});

it("closes the microphone at once when cancelled while it opens", async () => {
  const track = { stop: vi.fn() };
  const close = vi.fn(async () => {});
  vi.stubGlobal("navigator", { mediaDevices: { getUserMedia: async () => ({ getTracks: () => [track] }) } });
  const loading = Promise.withResolvers<void>();
  const addModule = vi.fn(() => loading.promise);
  vi.stubGlobal(
    "AudioContext",
    class {
      audioWorklet = { addModule };
      resume = async () => {};
      close = close;
    },
  );
  const abort = new AbortController();
  const started = startRecorder(
    { hints: [], live: () => false, signal: abort.signal },
    { onDraft: () => {}, onEnded: () => {} },
  );
  await vi.waitFor(() => expect(addModule).toHaveBeenCalled());
  abort.abort();
  expect(track.stop).toHaveBeenCalledOnce();
  expect(close).toHaveBeenCalledOnce();
  loading.resolve();
  await expect(started).rejects.toThrow();
  expect(close).toHaveBeenCalledOnce();
});

/** A microphone and Speech server the test drives: `speak` feeds sound, `answers` holds each request's answer. */
function fakeMicrophone() {
  // The recorder sets its handler on the node's port; all nodes share this one.
  const port = { onmessage: (_: { data: Float32Array }) => {} };
  let encoded = Promise.resolve();
  const answers: PromiseWithResolvers<SpeechText>[] = [];
  const media = { getTracks: () => [], getAudioTracks: () => [] };
  vi.stubGlobal("navigator", { mediaDevices: { getUserMedia: async () => media } });
  vi.stubGlobal("document", { addEventListener: () => {}, removeEventListener: () => {} });
  vi.stubGlobal(
    "AudioContext",
    class {
      sampleRate = 16_000;
      audioWorklet = { addModule: async () => {} };
      resume = async () => {};
      close = async () => {};
      createMediaStreamSource = () => ({ connect: () => ({ connect: () => {} }) });
    },
  );
  vi.stubGlobal(
    "AudioWorkletNode",
    class {
      port = port;
    },
  );
  vi.stubGlobal(
    "OfflineAudioContext",
    class {
      createBuffer = () => ({ copyToChannel: () => {} });
      createBufferSource = () => ({ connect: () => {}, start: () => {} });
      startRendering = () => encoded.then(() => ({ getChannelData: () => new Float32Array(1) }));
    },
  );
  vi.mocked(transcribeSpeech).mockImplementation(() => answers[answers.push(Promise.withResolvers()) - 1]!.promise);
  return {
    answers,
    /** Holds the encoding of every piece until `done`. */
    hold: (done: Promise<void>) => (encoded = done),
    open: () =>
      startRecorder(
        { hints: [], live: () => false, signal: new AbortController().signal },
        { onDraft: () => {}, onEnded: () => {} },
      ),
    /** A second of speech, then a pause that ends a piece when `pause`. */
    speak: (pause: boolean) =>
      [...Array(8).fill(0.2), ...Array(pause ? 6 : 0).fill(0)].forEach((level) =>
        port.onmessage({ data: new Float32Array(2048).fill(level) }),
      ),
  };
}

// Past the fakes' answers every step is a microtask, so one timer turn runs them all.
const settle = () => new Promise((done) => setTimeout(done));
const FAILED = { ok: false, code: "speech_unreachable", message: null } as const;

it("refuses a second recording until the first ends, and starts no request after cancel: not for a piece still being encoded, nor to resend one that fails later", async () => {
  const mic = fakeMicrophone();
  const encoding = Promise.withResolvers<void>();
  mic.hold(encoding.promise);
  const cancelled = await mic.open();
  await expect(mic.open()).rejects.toThrow("Another recording is still running.");
  mic.speak(true);
  cancelled.cancel();
  encoding.resolve();
  await settle();
  expect(transcribeSpeech).not.toHaveBeenCalled();

  const stopped = await mic.open();
  mic.speak(true);
  mic.speak(false);
  const final = stopped.stop()!();
  await vi.waitFor(() => expect(transcribeSpeech).toHaveBeenCalledTimes(2));
  stopped.cancel();
  mic.answers[0]!.resolve(FAILED);
  await final;
  expect(transcribeSpeech).toHaveBeenCalledTimes(2);
});

it("at Stop a cloud provider gets the rest at once and failed pieces again one at a time, joined in order", async () => {
  const mic = fakeMicrophone();
  const recorder = await mic.open();
  for (const piece of [0, 1]) {
    mic.speak(true);
    await vi.waitFor(() => expect(transcribeSpeech).toHaveBeenCalledTimes(piece + 1));
    mic.answers[piece]!.resolve(FAILED);
  }
  mic.speak(false);
  const final = recorder.stop()!();
  // The rest, and the first failed piece; the second waits for it.
  await vi.waitFor(() => expect(transcribeSpeech).toHaveBeenCalledTimes(4));
  await settle();
  expect(transcribeSpeech).toHaveBeenCalledTimes(4);
  mic.answers[3]!.resolve({ ok: true, text: "run" });
  await vi.waitFor(() => expect(transcribeSpeech).toHaveBeenCalledTimes(5));
  mic.answers[4]!.resolve({ ok: true, text: "clippy" });
  mic.answers[2]!.resolve({ ok: true, text: "now" });
  expect(await final).toEqual({ ok: true, text: "run clippy now" });
});

it.each([
  ["Please", "Please re", "Please"],
  ["please rebase the work", "Please rebase the worktree on", "Please rebase the"],
  ["", "Please", ""],
  ["run clippy", "Run Clippy, then", "Run Clippy,"],
])("after %j, %j holds up to %j", (before, now, settled) => {
  expect(now.slice(0, settledLength(before, now))).toBe(settled);
});
