import { afterEach, describe, expect, it, vi, type Mock } from "vitest";
import { transcribeSpeech, type SpeechText } from "../api";
import { holdSounds } from "../soundPlayer";
import { microphoneInUse, NoSound, settledLength, startRecorder, type SpeechPolicy } from "../speechRecorder";

vi.mock("../api");
vi.mock("../soundPlayer", () => ({ holdSounds: vi.fn() }));

const CLOUD: SpeechPolicy = { provider: "elevenlabs", live: false };
const OWN: SpeechPolicy = { provider: "own", live: true };

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("a microphone that does not open as it should, as an iPhone's can after its permission or a time in the background", () => {
  type Kind = "sound" | "never given" | "no worklet" | "no block" | "stops" | "ends" | "zeros";
  /** The microphones of one start after the other; each start opens one. */
  function phone(...kinds: Kind[]) {
    vi.useFakeTimers();
    const tracks: { stop: Mock; onended: () => void }[] = [];
    const contexts: { close: Mock }[] = [];
    const page = Object.assign(new EventTarget(), { hidden: false });
    let give!: () => void;
    let asked = 0;
    /** Of the microphone that is open. */
    let kind: Kind;
    const getUserMedia = async () => {
      expect(holdSounds).toHaveBeenLastCalledWith(true);
      const mine = kinds[asked++]!;
      if (mine === "never given") await new Promise<void>((resolve) => (give = resolve));
      kind = mine;
      const track = { stop: vi.fn(), onended: () => {} };
      tracks.push(track);
      return { getTracks: () => [track], getAudioTracks: () => [track] };
    };
    vi.stubGlobal("navigator", { mediaDevices: { getUserMedia } });
    vi.stubGlobal("document", page);
    vi.stubGlobal(
      "AudioContext",
      class {
        sampleRate = 48_000;
        audioWorklet = { addModule: () => (kind === "no worklet" ? new Promise(() => {}) : Promise.resolve()) };
        close = vi.fn(async () => {});
        // An interrupted one never answers.
        resume = () => new Promise<void>(() => {});
        createMediaStreamSource = () => ({ connect: () => ({ connect: () => {} }) });
        constructor() {
          contexts.push(this);
        }
      },
    );
    vi.stubGlobal(
      "AudioWorkletNode",
      class {
        port = { onmessage: (_: { data: Float32Array }) => {} };
        constructor() {
          if (kind === "no block") return;
          const level = kind === "sound" ? 0.2 : 0;
          const block = () => this.port.onmessage({ data: new Float32Array(2048).fill(level) });
          if (kind === "stops") setTimeout(block, 43);
          else setInterval(block, 43);
        }
      },
    );
    const events = { onDraft: () => {}, onEnded: vi.fn(), onSilent: vi.fn() };
    const start = (signal = new AbortController().signal) => {
      const started = startRecorder({ hints: [], policy: async () => CLOUD, signal }, events);
      return {
        started,
        refused: started.then(
          () => null,
          (e: unknown) => e,
        ),
      };
    };
    return { start, tracks, contexts, page, ...events, give: () => give() };
  }

  it.each<[string, Kind, number]>([
    ["the microphone never comes", "never given", 30_000],
    ["the sound worklet never loads", "no worklet", 5000],
    ["no sound comes", "no block", 5000],
    ["the page is hidden", "zeros", 100],
  ])("%s: says so in time, lets go of all of it, and opens at the next try", async (why, kind, ms) => {
    const { start, tracks, contexts, page } = phone(kind, "sound");
    page.hidden = why === "the page is hidden";
    const { refused } = start();
    await vi.advanceTimersByTimeAsync(ms - 50);
    expect(microphoneInUse()).toBe(!page.hidden);
    await vi.advanceTimersByTimeAsync(100);
    expect(await refused).toBeInstanceOf(NoSound);
    expect(microphoneInUse()).toBe(false);
    expect(tracks.every(({ stop }) => stop.mock.calls.length === 1)).toBe(true);
    expect(contexts.every(({ close }) => close.mock.calls.length === 1)).toBe(true);
    expect(vi.mocked(holdSounds).mock.calls).toEqual([[true], [false]]);
    page.hidden = false;
    const { started } = start();
    await vi.advanceTimersByTimeAsync(100);
    (await started).cancel();
    expect(tracks.at(-1)!.stop).toHaveBeenCalledOnce();
  });

  it.each([
    ["the limit", 30_000],
    ["a cancel", 1000],
  ])(
    "the microphone comes after %s: switches it off, and leaves the recording that runs by then alone",
    async (_, ms) => {
      const { start, tracks, give } = phone("never given", "sound");
      const abort = new AbortController();
      const { refused } = start(abort.signal);
      await vi.advanceTimersByTimeAsync(ms);
      abort.abort();
      const { started } = start();
      await vi.advanceTimersByTimeAsync(100);
      give();
      await vi.advanceTimersByTimeAsync(0);
      expect(await refused).toBeInstanceOf(Error);
      expect(tracks.map(({ stop }) => stop.mock.calls.length > 0)).toEqual([false, true]);
      expect(microphoneInUse()).toBe(true);
      (await started).cancel();
      expect(vi.mocked(holdSounds).mock.calls).toEqual([[true], [false], [true], [false]]);
    },
  );

  it("opens slowly: says so and takes the word back; cancelled before, says none", async () => {
    const late = phone("never given");
    const { started } = late.start();
    await vi.advanceTimersByTimeAsync(9000);
    expect(late.onSilent.mock.calls).toEqual([[true]]);
    late.give();
    await vi.advanceTimersByTimeAsync(100);
    expect(late.onSilent.mock.calls).toEqual([[true], [false]]);
    (await started).cancel();
    const cancelled = phone("never given");
    const abort = new AbortController();
    void cancelled.start(abort.signal);
    abort.abort();
    await vi.advanceTimersByTimeAsync(9000);
    expect(cancelled.onSilent).not.toHaveBeenCalled();
  });

  it.each<[string, Kind]>([
    ["no more sound comes", "stops"],
    ["the system takes the microphone away", "ends"],
  ])("%s in a recording: ends it", async (_, kind) => {
    const { start, tracks, onEnded } = phone(kind);
    const { started } = start();
    await vi.advanceTimersByTimeAsync(100);
    const recorder = await started;
    expect(onEnded).not.toHaveBeenCalled();
    if (kind === "ends") tracks[0]!.onended();
    await vi.advanceTimersByTimeAsync(5000);
    expect(onEnded).toHaveBeenCalledOnce();
    expect(recorder.stop()).toBeNull();
    expect(tracks[0]!.stop).toHaveBeenCalledOnce();
  });

  it("only zeros come: says that it hears nothing, and goes on", async () => {
    const { start, onSilent, onEnded } = phone("zeros");
    const { started } = start();
    await vi.advanceTimersByTimeAsync(20_000);
    expect(onSilent.mock.calls).toEqual([[true]]);
    expect(onEnded).not.toHaveBeenCalled();
    expect((await started).stop()).toBeNull();
  });
});

type Place = { secure?: boolean; app?: boolean; touch?: number; media?: object };
const denied = { getUserMedia: () => Promise.reject(new DOMException("", "NotAllowedError")) };
it.each([
  ["http", { secure: false }, /needs https/],
  ["the app on a Mac", { app: true, touch: 0 }, /^The app can't use the microphone yet\. Open aoe in a browser/],
  ["the app on a phone", { app: true, touch: 5 }, /^The app gets no microphone\. If Lockdown Mode is on/],
  ["a browser", {}, /^This browser gives web pages no microphone\. If Lockdown Mode is on/],
  ["refused in the app", { app: true, touch: 5, media: denied }, /for the aoe app in this device's settings/],
  ["refused in a browser", { media: denied }, /for this site in the browser's settings/],
])("says why there is no microphone: %s", async (_, { secure = true, app = false, touch = 0, media }: Place, why) => {
  vi.stubGlobal("window", { isSecureContext: secure, location: { hostname: "aoe.example" } });
  const userAgent = app ? "Safari AoEApp/1" : "Safari";
  vi.stubGlobal("navigator", { userAgent, maxTouchPoints: touch, mediaDevices: media });
  const started = startRecorder(
    { hints: [], policy: async () => CLOUD, signal: new AbortController().signal },
    { onDraft: () => {}, onEnded: () => {} },
  );
  await expect(started).rejects.toThrow(why);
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
    { hints: [], policy: async () => CLOUD, signal: abort.signal },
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
  /** How many blocks each request holds. */
  const sizes: number[] = [];
  /** The first sample of each block that was encoded. */
  const samples: number[] = [];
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
      constructor() {
        // One block of silence, since a recording begins with its first.
        queueMicrotask(() => port.onmessage({ data: new Float32Array(2048) }));
      }
    },
  );
  vi.stubGlobal(
    "OfflineAudioContext",
    class {
      createBuffer = (_: number, length: number) => {
        sizes.push(length / 2048);
        return { copyToChannel: (block: Float32Array) => samples.push(block[0]!) };
      };
      createBufferSource = () => ({ connect: () => {}, start: () => {} });
      startRendering = () => encoded.then(() => ({ getChannelData: () => new Float32Array(1) }));
    },
  );
  vi.mocked(transcribeSpeech).mockImplementation(() => answers[answers.push(Promise.withResolvers()) - 1]!.promise);
  return {
    answers,
    sizes,
    samples,
    /** Holds the encoding of every piece until `done`. */
    hold: (done: Promise<void>) => (encoded = done),
    open: (policy = async (): Promise<SpeechPolicy | null> => CLOUD, onEnded = () => {}) =>
      startRecorder({ hints: [], policy, signal: new AbortController().signal }, { onDraft: () => {}, onEnded }),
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
  await settle();
  mic.speak(false);
  const final = stopped.stop()!();
  await vi.waitFor(() => expect(transcribeSpeech).toHaveBeenCalledTimes(2));
  stopped.cancel();
  mic.answers[0]!.resolve(FAILED);
  await final;
  expect(transcribeSpeech).toHaveBeenCalledTimes(2);
});

describe("where a page has no microphone and the phone app records", () => {
  /** `say` hands over what the app recorded, null when it ended the recording by itself. */
  function app() {
    const mic = fakeMicrophone();
    const pieces: (Float32Array | null)[] = [];
    let next = () => {};
    const close = vi.fn();
    const read = async () => {
      if (pieces.length === 0) await new Promise<void>((resolve) => (next = resolve));
      return pieces.shift()!;
    };
    const openMicrophone = vi.fn(async () => ({ rate: 16_000, read, close }));
    vi.stubGlobal("navigator", { userAgent: "AoEApp/1" });
    vi.stubGlobal("window", { aoeApp: { openMicrophone } });
    const say = (piece: Float32Array | null) => {
      pieces.push(piece);
      next();
    };
    return { ...mic, close, openMicrophone, say };
  }

  it("takes its sound in pieces of any length, and ends with it", async () => {
    const { answers, sizes, samples, open, say, close } = app();
    const onEnded = vi.fn();
    const opening = open(undefined, onEnded);
    // Each block with its own loudness.
    const spoken = Float32Array.from({ length: 8 * 2048 }, (_, i) => (Math.floor(i / 2048) + 1) / 16);
    say(spoken.slice(0, 1000));
    say(spoken.slice(1000, 2600));
    const recorder = await opening;
    say(spoken.slice(2600));
    await settle();
    expect(recorder.levels).toEqual([1, 2, 3, 4, 5, 6, 7, 8].map((n) => n / 16));
    expect(onEnded).not.toHaveBeenCalled();
    say(null);
    await vi.waitFor(() => expect(onEnded).toHaveBeenCalledOnce());
    const final = recorder.stop()!();
    expect(close).toHaveBeenCalledOnce();
    await vi.waitFor(() => expect(answers).toHaveLength(1));
    expect([sizes, samples]).toEqual([[8], recorder.levels]);
    answers[0]!.resolve({ ok: true, text: "run clippy" });
    expect(await final).toEqual({ ok: true, text: "run clippy" });
  });

  it("says why the app gives none, and lets go of what it had", async () => {
    const { open, say, close, openMicrophone } = app();
    openMicrophone.mockRejectedValueOnce(new Error("Allow the microphone in System Settings."));
    await expect(open()).rejects.toThrow("Allow the microphone in System Settings.");
    const none = open();
    say(null);
    await expect(none).rejects.toBeInstanceOf(NoSound);
    expect(close).toHaveBeenCalledOnce();
    expect(microphoneInUse()).toBe(false);
  });

  it("says that the recording is over only to a caller that has it, however early it ended", async () => {
    for (let turns = 0; turns < 20; turns++) {
      const { open, say } = app();
      const heard: string[] = [];
      const opening = open(undefined, () => heard.push("over")).then((recorder) => {
        heard.push("recorder");
        return recorder;
      });
      say(new Float32Array(2048));
      for (let turn = 0; turn < turns; turn++) await Promise.resolve();
      say(null);
      const recorder = await opening;
      await vi.waitFor(() => expect(heard).toContain("over"));
      expect(heard, `after ${turns} turns`).toEqual(["recorder", "over"]);
      recorder.cancel();
    }
  });

  it.each(["the limit", "a cancel"])("is allowed only after %s: closes the microphone at once", async (after) => {
    vi.useFakeTimers();
    const { close, openMicrophone } = app();
    const allowed = Promise.withResolvers<Awaited<ReturnType<typeof openMicrophone>>>();
    openMicrophone.mockReturnValueOnce(allowed.promise);
    const abort = new AbortController();
    const failed = vi.fn();
    startRecorder(
      { hints: [], policy: async () => CLOUD, signal: abort.signal },
      { onDraft: () => {}, onEnded: () => {} },
    ).catch(failed);
    await vi.advanceTimersByTimeAsync(1000);
    expect(microphoneInUse()).toBe(true);
    if (after === "a cancel") abort.abort();
    else {
      await vi.advanceTimersByTimeAsync(29_000);
      expect(failed).toHaveBeenCalledOnce();
    }
    expect(microphoneInUse()).toBe(false);
    expect(close).not.toHaveBeenCalled();
    // It would go on for as long as someone reads it.
    const read = vi.fn(() => new Promise<never>(() => {}));
    allowed.resolve({ rate: 16_000, read, close });
    await vi.advanceTimersByTimeAsync(0);
    expect(failed).toHaveBeenCalledOnce();
    expect(close).toHaveBeenCalledOnce();
    expect(read).not.toHaveBeenCalled();
  });
});

it("lets go of the microphone when the sound can't be read, so the next recording starts", async () => {
  const mic = fakeMicrophone();
  const Node = globalThis.AudioWorkletNode;
  vi.stubGlobal("AudioWorkletNode", vi.fn().mockThrow(new Error("no node")));
  await expect(mic.open()).rejects.toThrow("The microphone did not open.");
  vi.stubGlobal("AudioWorkletNode", Node);
  (await mic.open()).cancel();
});

it("sends a hint cut inside an emoji without its half, and tells any error as a failure to try again", async () => {
  const mic = fakeMicrophone();
  const { transcribeSpeech: real } = await vi.importActual<typeof import("../api")>("../api");
  const fetched = vi.fn(async (_url: string, _init: RequestInit) => new Response(JSON.stringify({ text: "yes" })));
  vi.stubGlobal("fetch", fetched);
  const recording = await mic.open();
  mic.speak(false);
  const final = recording.stop()!;
  vi.mocked(transcribeSpeech).mockImplementation(() => {
    throw new URIError("malformed");
  });
  expect(await final()).toMatchObject({ ok: false });
  vi.mocked(transcribeSpeech).mockImplementation((file, _hints, provider) =>
    real(file, ["tmux", "Ship \ud83d"], provider),
  );
  expect(await final()).toEqual({ ok: true, text: "yes" });
  expect(fetched.mock.lastCall![1].headers).toMatchObject({ "AoE-Speech-Hints": "tmux%0AShip%20" });
  // A proxy in front of the Daemon may refuse a header of 8 KB.
  await real(new Blob(), ["tmux", ...Array<string>(100).fill("ж".repeat(200))], "own");
  const { "AoE-Speech-Hints": long } = fetched.mock.lastCall![1].headers as Record<string, string>;
  expect([long!.startsWith("tmux%0A%D0%B6"), long!.length <= 4000]).toEqual([true, true]);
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

it("sends nothing before it knows the provider, then each second once to a cloud one", async () => {
  const mic = fakeMicrophone();
  const known = Promise.withResolvers<SpeechPolicy>();
  const recorder = await mic.open(() => known.promise);
  mic.speak(true);
  mic.speak(true);
  await settle();
  expect(transcribeSpeech).not.toHaveBeenCalled();

  known.resolve(CLOUD);
  await vi.waitFor(() => expect(transcribeSpeech).toHaveBeenCalledOnce());
  mic.answers[0]!.resolve({ ok: true, text: "run clippy" });
  mic.speak(false);
  const final = recorder.stop()!();
  await vi.waitFor(() => expect(transcribeSpeech).toHaveBeenCalledTimes(2));
  mic.answers[1]!.resolve({ ok: true, text: "now" });
  expect(await final).toEqual({ ok: true, text: "run clippy now" });
  expect(mic.sizes).toEqual([28, 9]);
});

it("sends nothing at Stop when the provider stayed unknown; only Try again asks for it", async () => {
  const mic = fakeMicrophone();
  const recorder = await mic.open(vi.fn(async () => CLOUD as SpeechPolicy | null).mockResolvedValueOnce(null));
  mic.speak(true);
  const final = recorder.stop()!;
  expect(await final()).toMatchObject({ ok: false });
  expect(transcribeSpeech).not.toHaveBeenCalled();

  const again = final();
  await vi.waitFor(() => expect(transcribeSpeech).toHaveBeenCalledOnce());
  mic.answers[0]!.resolve({ ok: true, text: "run clippy" });
  expect(await again).toEqual({ ok: true, text: "run clippy" });
});

it("ends at a switch of the provider; only Try again asks the new one, for the sound without text", async () => {
  const CHANGED = { ok: false, code: "speech_changed", message: null } as const;
  const mic = fakeMicrophone();
  const onEnded = vi.fn();
  const recorder = await mic.open(vi.fn(async () => CLOUD).mockResolvedValueOnce(OWN), onEnded);
  const askedOf = () => vi.mocked(transcribeSpeech).mock.calls.map(([, , provider]) => provider);
  mic.speak(true);
  await vi.waitFor(() => expect(askedOf()).toEqual(["own"]));
  mic.answers[0]!.resolve({ ok: true, text: "run" });
  await settle();
  mic.speak(true);
  await vi.waitFor(() => expect(askedOf()).toEqual(["own", "own"]));
  mic.answers[1]!.resolve(CHANGED);
  await vi.waitFor(() => expect(onEnded).toHaveBeenCalledOnce());

  const final = recorder.stop()!;
  const refused = final();
  await vi.waitFor(() => expect(askedOf()).toEqual(["own", "own", "own"]));
  mic.answers[2]!.resolve(CHANGED);
  expect(await refused).toEqual(CHANGED);

  const again = final();
  await vi.waitFor(() => expect(askedOf().slice(3)).toEqual(["elevenlabs"]));
  mic.answers[3]!.resolve({ ok: true, text: "clippy" });
  expect(await again).toEqual({ ok: true, text: "run clippy" });
  expect(mic.sizes[3]).toBe(mic.sizes[1]);
});

it.each([
  ["Please", "Please re", "Please"],
  ["please rebase the work", "Please rebase the worktree on", "Please rebase the"],
  ["", "Please", ""],
  ["run clippy", "Run Clippy, then", "Run Clippy,"],
])("after %j, %j holds up to %j", (before, now, settled) => {
  expect(now.slice(0, settledLength(before, now))).toBe(settled);
});
