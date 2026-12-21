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

it("starts no request after cancel: not for a piece still being encoded, nor to resend one that fails later", async () => {
  // The recorder sets its handler on the node's port; all nodes share this one.
  const port = { onmessage: (_: { data: Float32Array }) => {} };
  let encoded = Promise.resolve();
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
  const answers: PromiseWithResolvers<SpeechText>[] = [];
  vi.mocked(transcribeSpeech).mockImplementation(() => {
    answers.push(Promise.withResolvers());
    // Only the first two are held; a third would be a resend.
    if (answers.length > 2) answers.at(-1)!.resolve({ ok: false, code: null, message: null });
    return answers.at(-1)!.promise;
  });
  const open = () =>
    startRecorder(
      { hints: [], live: () => false, signal: new AbortController().signal },
      { onDraft: () => {}, onEnded: () => {} },
    );
  /** A second of speech, then a pause that ends a piece when `pause`. */
  const speak = (pause: boolean) =>
    [...Array(8).fill(0.2), ...Array(pause ? 6 : 0).fill(0)].forEach((level) =>
      port.onmessage({ data: new Float32Array(2048).fill(level) }),
    );

  const encoding = Promise.withResolvers<void>();
  encoded = encoding.promise;
  const cancelled = await open();
  speak(true);
  cancelled.cancel();
  encoding.resolve();
  await new Promise((done) => setTimeout(done));
  expect(transcribeSpeech).not.toHaveBeenCalled();

  const stopped = await open();
  speak(true);
  speak(false);
  const final = stopped.stop()!();
  await vi.waitFor(() => expect(transcribeSpeech).toHaveBeenCalledTimes(2));
  stopped.cancel();
  answers[0]!.resolve({ ok: false, code: "speech_unreachable", message: null });
  await final;
  expect(transcribeSpeech).toHaveBeenCalledTimes(2);
});

it.each([
  ["Please", "Please re", "Please"],
  ["please rebase the work", "Please rebase the worktree on", "Please rebase the"],
  ["", "Please", ""],
  ["run clippy", "Run Clippy, then", "Run Clippy,"],
])("after %j, %j holds up to %j", (before, now, settled) => {
  expect(now.slice(0, settledLength(before, now))).toBe(settled);
});
