import { afterEach, describe, expect, it, vi, type Mock } from "vitest";
import { transcribeSpeech, type SpeechText } from "../api";
import { microphoneInUse, NoSound, settledLength, startRecorder, type SpeechPolicy } from "../speechRecorder";

vi.mock("../api");

const CLOUD: SpeechPolicy = { provider: "elevenlabs", live: false };
const OWN: SpeechPolicy = { provider: "own", live: true };

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("a microphone that is open but dead, as an iPhone's can be after its first permission or a time in the background", () => {
  type Kind =
    | "sound"
    | "none"
    | "one zero block"
    | "one block"
    | "zeros"
    | "muted"
    | "ended"
    | "once resumed again"
    | "one block, then zeros"
    | "ends before a word"
    | "never handed over"
    | "no worklet";
  /** How loud its blocks are; too quiet for a voice, where it is one block only. */
  const LEVEL: Partial<Record<Kind, number>> = {
    zeros: 0,
    muted: 0,
    "one zero block": 0,
    "one block": 0.001,
    "one block, then zeros": 0.001,
    "ends before a word": 0.001,
  };
  /** The microphone opened first, second and so on is of these kinds. */
  function phone(...kinds: Kind[]) {
    vi.useFakeTimers();
    const tracks: { stop: Mock }[] = [];
    let handOver!: () => void;
    const getUserMedia = vi.fn(async () => {
      const kind = kinds[tracks.length];
      if (kind === "never handed over") await new Promise<void>((resolve) => (handOver = resolve));
      const track = {
        stop: vi.fn(() => void told.push("let go")),
        muted: kind === "muted",
        readyState: kind === "ended" ? "ended" : "live",
        onended: () => {},
      };
      if (kind === "ends before a word") setTimeout(() => track.onended(), 500);
      tracks.push(track);
      return { getTracks: () => [track], getAudioTracks: () => [track] };
    });
    /** What iOS is told, and when a context or a track changes. */
    const told: string[] = [];
    const audioSession = Object.defineProperty({}, "type", { set: (type) => told.push(type) });
    vi.stubGlobal("navigator", { mediaDevices: { getUserMedia }, audioSession });
    const page = Object.assign(new EventTarget(), { hidden: false });
    vi.stubGlobal("document", page);
    const contexts: { close: Mock }[] = [];
    vi.stubGlobal(
      "AudioContext",
      class {
        sampleRate = 48_000;
        audioWorklet = {
          addModule: () => (kinds[tracks.length - 1] === "no worklet" ? new Promise(() => {}) : Promise.resolve()),
        };
        resumed = 0;
        close = vi.fn(async () => {});
        // An interrupted one never answers.
        resume = () => (this.resumed++, new Promise<void>(() => {}));
        constructor() {
          contexts.push(this);
          told.push("sound");
        }
        createMediaStreamSource = () => ({ connect: () => ({ connect: () => {} }) });
      },
    );
    vi.stubGlobal(
      "AudioWorkletNode",
      class {
        port = { onmessage: null as ((e: { data: Float32Array }) => void) | null };
        constructor(context: { resumed: number }) {
          const kind = kinds[tracks.length - 1];
          const before = context.resumed;
          let sent = 0;
          setInterval(() => {
            if (kind === "none" || (kind === "once resumed again" && context.resumed < before + 2)) return;
            const first = !sent++;
            if (!first && kind!.startsWith("one") && kind !== "one block, then zeros") return;
            const level = !first && kind === "one block, then zeros" ? 0 : (LEVEL[kind!] ?? 0.2);
            this.port.onmessage?.({ data: new Float32Array(2048).fill(level) });
          }, 43);
        }
      },
    );
    const onNoSound = vi.fn();
    const onSilent = vi.fn();
    const abort = new AbortController();
    const started = startRecorder(
      { hints: [], policy: async () => CLOUD, signal: abort.signal },
      { onDraft: () => {}, onEnded: () => {}, onNoSound, onSilent },
    );
    const refused = started.then(() => null, onNoSound);
    return { started, refused, tracks, contexts, page, onNoSound, onSilent, abort, told, handOver: () => handOver() };
  }

  it.each<[Kind, number]>([
    ["once resumed again", 1],
    ["none", 2],
    ["one zero block", 2],
    ["one block", 2],
    ["one block, then zeros", 2],
    ["ends before a word", 2],
    ["zeros", 2],
    ["muted", 2],
    ["ended", 2],
  ])("%s: hears by itself, the microphone opened %i times", async (kind, opened) => {
    const { started, tracks, contexts, onNoSound } = phone(kind, "sound");
    await vi.advanceTimersByTimeAsync(4000);
    const recorder = await started;
    expect([tracks.length, contexts.length]).toEqual([opened, opened]);
    if (opened === 2) {
      expect(tracks[0]!.stop).toHaveBeenCalled();
      expect(recorder.levels.at(-1)).toBeCloseTo(0.2);
    }
    expect(onNoSound).not.toHaveBeenCalled();
    recorder.cancel();
  });

  it.each<Kind>(["none", "zeros", "muted"])("%s twice: says so, and lets go of the microphone", async (kind) => {
    const { refused, tracks, contexts, onNoSound } = phone(kind, kind);
    await vi.advanceTimersByTimeAsync(12_000);
    await refused;
    expect(onNoSound).toHaveBeenCalledExactlyOnceWith(expect.any(NoSound));
    expect(onNoSound.mock.lastCall![0].message).toContain("close the app and open it again");
    expect(tracks.map((track) => track.stop.mock.calls.length > 0)).toEqual([true, true]);
    expect(contexts.every((context) => context.close.mock.calls.length > 0)).toBe(true);
    expect(microphoneInUse()).toBe(false);
  });

  it.each<[Kind, Kind]>([
    ["none", "never handed over"],
    ["no worklet", "sound"],
  ])("%s, then %s: says so instead of opening for ever", async (...kinds) => {
    const { refused, tracks, onNoSound } = phone(...kinds);
    await vi.advanceTimersByTimeAsync(8000);
    await refused;
    expect(onNoSound).toHaveBeenCalledExactlyOnceWith(expect.any(NoSound));
    expect(tracks.every((track) => track.stop.mock.calls.length > 0)).toBe(true);
    expect(microphoneInUse()).toBe(false);
  });

  it("not handed over at first: waits, says so, and closes one that comes after the cancel", async () => {
    const { tracks, onSilent, onNoSound, abort, handOver, told } = phone("never handed over");
    await vi.advanceTimersByTimeAsync(60_000);
    expect(onSilent.mock.calls).toEqual([[true]]);
    expect(onNoSound).not.toHaveBeenCalled();
    abort.abort();
    expect(microphoneInUse()).toBe(false);
    handOver();
    await vi.advanceTimersByTimeAsync(0);
    expect(tracks[0]!.stop).toHaveBeenCalled();
    // A newer recording may run by then: iOS is told no second time that it is over.
    expect(told.filter((x) => x === "auto")).toHaveLength(1);
  });

  it("handed over late: takes the word back; cancelled before, says none", async () => {
    const late = phone("never handed over");
    await vi.advanceTimersByTimeAsync(9000);
    late.handOver();
    await vi.advanceTimersByTimeAsync(100);
    expect(late.onSilent.mock.calls).toEqual([[true], [false]]);
    (await late.started).cancel();
    const cancelled = phone("never handed over");
    cancelled.abort.abort();
    await vi.advanceTimersByTimeAsync(9000);
    expect(cancelled.onSilent).not.toHaveBeenCalled();
  });

  it("tells iOS that it records before any sound starts, until the recording is over", async () => {
    const { started, told } = phone("none", "sound");
    await vi.advanceTimersByTimeAsync(4000);
    expect(told).toEqual(["play-and-record", "sound", "let go", "sound"]);
    (await started).cancel();
    expect(told.slice(4, 6)).toEqual(["auto", "let go"]);
  });

  it("allowed while another app is in front: lets go, and opens anew once the page is back", async () => {
    const { started, tracks, contexts, page, told } = phone("sound", "sound");
    page.hidden = true;
    await vi.advanceTimersByTimeAsync(60_000);
    expect(tracks).toHaveLength(1);
    expect(tracks[0]!.stop).toHaveBeenCalled();
    expect(contexts[0]!.close).toHaveBeenCalled();
    expect(told.at(-2)).toBe("auto");
    page.hidden = false;
    page.dispatchEvent(new Event("visibilitychange"));
    await vi.advanceTimersByTimeAsync(100);
    expect(told.filter((x) => x !== "let go")).toEqual([
      "play-and-record",
      "sound",
      "auto",
      "play-and-record",
      "sound",
    ]);
    (await started).cancel();
    expect(tracks).toHaveLength(2);
  });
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
      createBuffer = (_: number, samples: number) => {
        sizes.push(samples / 2048);
        return { copyToChannel: () => {} };
      };
      createBufferSource = () => ({ connect: () => {}, start: () => {} });
      startRendering = () => encoded.then(() => ({ getChannelData: () => new Float32Array(1) }));
    },
  );
  vi.mocked(transcribeSpeech).mockImplementation(() => answers[answers.push(Promise.withResolvers()) - 1]!.promise);
  return {
    answers,
    sizes,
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
