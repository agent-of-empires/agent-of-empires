// Turns the microphone into text through the Daemon: drafts while the user speaks, then the final text at Stop.

import { transcribeSpeech, type SpeechText } from "./api";
// Served as a file, since the page's policy allows no inline script.
import workletUrl from "./speechWorklet.js?url&no-inline";
import { isNativeApp, isSecureOrigin } from "./platform";
import { holdSounds } from "./soundPlayer";
import { holdScreenWakeLock } from "./wakeLock";
import { type AppSound, phoneApp } from "./phoneApp";

/** What Speech servers take. */
const RATE = 16_000;
const BLOCK = 2048;
/** A pause this long ends a piece. */
const PAUSE_S = 0.6;
const LONGEST_PIECE_S = 30;
/** The Daemon takes a little more than this in one recording. */
const LONGEST_S = 300;
const SHORTEST_S = 0.4;
/** How often the running piece goes out again, when that costs nothing. */
const LIVE_S = 1;
/** This long without any sound is worth a word to the user. */
const SILENT_S = 3;
/** This long for the microphone itself: iOS may be asking for the permission. */
const ASK_MS = 30_000;
/** This long for each later step, and between two blocks of sound: one takes a twentieth of a second. */
const SOUND_MS = 5000;
/** Opening longer than this is worth a word to the user. */
const SLOW_MS = 8000;

/** Follows the loudness of a recording and says when a piece of it is worth a draft. */
export class PauseCutter {
  /** Whether anything louder than the room was heard at all. */
  heard = false;
  /** Whether the running piece has speech in it. */
  spoke = false;
  private quiet = 0;
  private length = 0;
  private floor = 0.01;

  /** Takes the next `seconds` of sound; true ends a piece there. */
  push(loudness: number, seconds: number): boolean {
    this.length += seconds;
    // The room's own noise: falls at once, rises slowly.
    this.floor = Math.min(loudness, this.floor + (loudness - this.floor) * 0.01);
    if (loudness > Math.max(0.006, this.floor * 3)) {
      this.heard = this.spoke = true;
      this.quiet = 0;
    } else {
      this.quiet += seconds;
    }
    if (!this.spoke || (this.quiet < PAUSE_S && this.length < LONGEST_PIECE_S)) return false;
    this.spoke = false;
    this.length = 0;
    return true;
  }
}

function loudness(block: Float32Array): number {
  let sum = 0;
  for (const sample of block) sum += sample * sample;
  return Math.sqrt(sum / block.length);
}

const bare = (word: string) => word.toLowerCase().replace(/[^\p{L}\p{N}]/gu, "");

/** How much of `now` the server had heard the same way before: up to there the text will hardly change. */
export function settledLength(before: string, now: string): number {
  const old = before.split(/\s+/).map(bare);
  let length = 0;
  for (const [i, { 0: word, index }] of [...now.matchAll(/\S+/g)].entries()) {
    if (bare(word) !== old[i]) break;
    length = index + word.length;
  }
  return length;
}

/** One 16 kHz mono WAV file. */
async function wav(blocks: Float32Array<ArrayBuffer>[], rate: number): Promise<Blob> {
  const samples = blocks.length * BLOCK;
  const offline = new OfflineAudioContext(1, Math.ceil((samples * RATE) / rate), RATE);
  const buffer = offline.createBuffer(1, samples, rate);
  blocks.forEach((block, i) => buffer.copyToChannel(block, 0, i * BLOCK));
  const source = offline.createBufferSource();
  source.buffer = buffer;
  source.connect(offline.destination);
  source.start();
  const sound = (await offline.startRendering()).getChannelData(0);

  const bytes = sound.length * 2;
  const out = new DataView(new ArrayBuffer(44 + bytes));
  const word = (at: number, text: string) => [...text].forEach((c, i) => out.setUint8(at + i, c.charCodeAt(0)));
  word(0, "RIFF");
  out.setUint32(4, 36 + bytes, true);
  word(8, "WAVEfmt ");
  out.setUint32(16, 16, true);
  out.setUint16(20, 1, true);
  out.setUint16(22, 1, true);
  out.setUint32(24, RATE, true);
  out.setUint32(28, RATE * 2, true);
  out.setUint16(32, 2, true);
  out.setUint16(34, 16, true);
  word(36, "data");
  out.setUint32(40, bytes, true);
  sound.forEach((sample, i) => out.setInt16(44 + i * 2, Math.max(-1, Math.min(1, sample)) * 32767, true));
  return new Blob([out], { type: "audio/wav" });
}

/** Where a recording goes, and whether hearing the same sound again there costs nothing. */
export interface SpeechPolicy {
  provider: string;
  live: boolean;
}

export interface RecorderEvents {
  /** Everything recognised so far, and how much of it still holds next time. The final text replaces it. */
  onDraft: (text: string, settled?: number) => void;
  /** True after a few seconds without any sound, also while it still opens, false once there is some. */
  onSilent?: (silent: boolean) => void;
  /** The recording ended without `stop`: too long, the app went to the background, no more sound comes. */
  onEnded: () => void;
}

export interface Recorder {
  /** The loudness of each block so far, about 23 a second. */
  levels: readonly number[];
  /** Ends the recording. Null when nobody spoke. */
  stop: () => (() => Promise<SpeechText>) | null;
  /** Ends it and forgets the sound; also after `stop`, so no request starts after it. */
  cancel: () => void;
}

const REFUSED: Record<string, string> = {
  NotAllowedError: "Allow the microphone for this site in the browser's settings.",
  NotFoundError: "No microphone was found.",
  NotReadableError: "Another app is using the microphone.",
};

const refused = (name: string) =>
  name === "NotAllowedError" && isNativeApp()
    ? "Allow the microphone for the aoe app in this device's settings."
    : (REFUSED[name] ?? "The microphone did not open.");

/** No sound came from the microphone in time. */
export class NoSound extends Error {
  constructor() {
    super("The microphone sends no sound. If it stays so, close the app and open it again.");
  }
}

/** WebKit can leave any of the opening's steps unanswered. */
const inTime = <T>(step: Promise<T>, ms: number) => {
  let limit: ReturnType<typeof setTimeout>;
  const late = new Promise<never>((_, reject) => (limit = setTimeout(() => reject(new NoSound()), ms)));
  return Promise.race([step, late]).finally(() => clearTimeout(limit));
};

/** Why the page has no `mediaDevices`. Lockdown Mode takes it away; WebKit has none for an iPhone app on a Mac. */
const noMicrophone = () => {
  if (!isSecureOrigin()) return "The microphone needs https. Open aoe over its https address.";
  if (!isNativeApp())
    return "This browser gives web pages no microphone. If Lockdown Mode is on, it blocks it. Otherwise try another browser.";
  // The app's name for itself is the same everywhere, but only a Mac has no touch points.
  if (navigator.maxTouchPoints === 0) return "The app can't use the microphone yet. Open aoe in a browser to dictate.";
  return "The app gets no microphone. If Lockdown Mode is on, it blocks it, also in browsers.";
};

let inUse = false;
/** Whether something in this dashboard records: one microphone serves one text field at a time. */
export const microphoneInUse = () => inUse;

/** Reads the app's recording until it is over, and cuts it into blocks as the worklet does. */
async function readBlocks(sound: AppSound, onBlock: (block: Float32Array<ArrayBuffer>) => void): Promise<void> {
  let block = new Float32Array(BLOCK);
  let filled = 0;
  for (let piece = await sound.read(); piece; piece = await sound.read()) {
    for (const sample of piece) {
      block[filled++] = sample;
      if (filled < BLOCK) continue;
      onBlock(block);
      block = new Float32Array(BLOCK);
      filled = 0;
    }
  }
}

/**
 * Opens the microphone, and resolves once sound comes from it. Rejects with a message for the user; with `NoSound`,
 * trying again can help.
 */
export async function startRecorder(
  {
    hints,
    policy,
    signal,
  }: {
    hints: string[];
    /** Asked at the start and before each Try again; null when the Daemon does not answer. No sound leaves before. */
    policy: () => Promise<SpeechPolicy | null>;
    /** Aborting it while the microphone opens closes it at once. */
    signal: AbortSignal;
  },
  { onDraft, onSilent, onEnded }: RecorderEvents,
): Promise<Recorder> {
  const openMicrophone = phoneApp()?.openMicrophone;
  if (!openMicrophone && !navigator.mediaDevices) throw new Error(noMicrophone());
  if (inUse) throw new Error("Another recording is still running.");
  inUse = true;
  holdSounds(true);
  let asked: Promise<SpeechPolicy | null> | null = policy();
  let stream: MediaStream | undefined;
  let context: AudioContext | undefined;
  let fromApp: AppSound | undefined;
  let closed = false;
  const close = () => {
    stream?.getTracks().forEach((track) => track.stop());
    context?.close().catch(() => {});
    fromApp?.close();
    context = undefined;
    fromApp = undefined;
    if (closed) return;
    closed = true;
    inUse = false;
    holdSounds(false);
  };
  const stillWanted = () => {
    if (closed) throw new DOMException("", "AbortError");
  };
  /** What came before the recording began. */
  const early: Float32Array<ArrayBuffer>[] = [];
  let onBlock: (block: Float32Array<ArrayBuffer>) => void = (block) => early.push(block);
  let onOver: () => void = () => {};
  /** The app has ended its recording. */
  let over = false;
  /** Resolves with the first block. */
  const firstBlock = () =>
    new Promise<void>((come, fail) => {
      onBlock = (block) => come(void early.push(block));
      onOver = () => fail(new NoSound());
    });
  const openAppSound = async (open: () => Promise<AppSound>) => {
    const given = open().then((sound) => {
      fromApp = sound;
      if (closed) close();
      return sound;
    });
    const sound = await inTime(given, ASK_MS);
    stillWanted();
    const first = firstBlock();
    void readBlocks(sound, (block) => onBlock(block))
      .catch(() => {})
      .then(() => {
        over = true;
        onOver();
      });
    await inTime(first, SOUND_MS);
    return sound.rate;
  };
  const openSound = async () => {
    const given = navigator.mediaDevices
      .getUserMedia({
        audio: { channelCount: 1, echoCancellation: true, noiseSuppression: true, autoGainControl: true },
      })
      .then((media) => {
        stream = media;
        // Given after the limit or a cancel, it is still on.
        if (closed) close();
      });
    await inTime(given, ASK_MS);
    stillWanted();
    // After the microphone, which changes the kind of sound on iOS. A page that records needs no tap to start sound.
    const sound = (context = new AudioContext());
    sound.resume().catch(() => {});
    await inTime(sound.audioWorklet.addModule(workletUrl), SOUND_MS);
    stillWanted();
    const node = new AudioWorkletNode(sound, "aoe-speech");
    const first = firstBlock();
    node.port.onmessage = ({ data }: MessageEvent<Float32Array<ArrayBuffer>>) => onBlock(data);
    // It puts out silence; only a connected node runs in every browser.
    sound.createMediaStreamSource(stream!).connect(node).connect(sound.destination);
    await inTime(first, SOUND_MS);
    return sound.sampleRate;
  };
  signal.addEventListener("abort", close);
  let slow = false;
  const slowly = setTimeout(() => !closed && onSilent?.((slow = true)), SLOW_MS);
  let rate: number;
  try {
    rate = await (openMicrophone ? openAppSound(openMicrophone) : openSound());
    stillWanted();
    // Nobody sees that it records.
    if (document.hidden) throw new NoSound();
  } catch (e) {
    close();
    if (openMicrophone && !(e instanceof NoSound))
      throw new Error((e as Error).message || "The microphone did not open.", { cause: e });
    if (e instanceof NoSound) throw e;
    throw new Error(refused((e as Error).name), { cause: e });
  } finally {
    clearTimeout(slowly);
    signal.removeEventListener("abort", close);
  }
  if (slow) onSilent?.(false);

  const perSecond = rate / BLOCK;
  const blocks: Float32Array<ArrayBuffer>[] = [];
  const levels: number[] = [];
  const cutter = new PauseCutter();
  /** Ends the recording when no more sound comes. */
  let limit: ReturnType<typeof setTimeout>;
  let open = true;
  let silent = false;
  /** The cut pieces in order; with a cloud provider they make the final text. */
  const pieces: { sound: Float32Array<ArrayBuffer>[]; answer?: Promise<SpeechText> }[] = [];
  let cancelled = false;
  /** Never rejects: a recording must not wait for its text for ever. */
  const hear = async (sound: Float32Array<ArrayBuffer>[], { provider }: SpeechPolicy): Promise<SpeechText> => {
    let message: string | null = "The browser could not read the recording.";
    try {
      const file = await wav(sound, rate);
      message = null;
      if (!cancelled) return await transcribeSpeech(file, hints, provider);
    } catch {
      // Told as any other failure, with Try again.
    }
    return { ok: false, code: null, message };
  };
  const hearPiece = (piece: (typeof pieces)[number], bound: SpeechPolicy) => (piece.answer = hear(piece.sound, bound));
  /** The text of the pieces that ended, and of the running one. */
  let ended = "";
  let running = "";
  let from = 0;
  let cut: number | null = null;
  let next = 0;
  let sending = false;

  // One draft at a time: what is said meanwhile goes along with the next one.
  const draft = async () => {
    if (sending) return;
    sending = true;
    // Without an answer there are no drafts, and Stop offers Try again.
    const bound = await asked;
    while (bound && open && (cut !== null || (bound.live && cutter.spoke && blocks.length >= next))) {
      const end = cut;
      cut = null;
      const sent = blocks.length;
      let result: SpeechText;
      if (end === null) result = await hear(blocks.slice(from), bound);
      else {
        const piece = { sound: blocks.slice(from, end) };
        from = end;
        pieces.push(piece);
        result = await hearPiece(piece, bound);
      }
      // The server rests at least as long as it worked.
      next = Math.max(sent + LIVE_S * perSecond, 2 * blocks.length - sent);
      if (!open) break;
      if (!result.ok && result.code === "speech_changed") return finish();
      // A lost draft changes nothing, since the final text covers it.
      const text = result.ok ? result.text : running;
      const join = (...parts: string[]) => parts.filter(Boolean).join(" ");
      if (end !== null) {
        ended = join(ended, text);
        running = "";
        if (ended) onDraft(ended);
        continue;
      }
      // The server ends every answer like a sentence, also in the middle of one.
      const now = text.replace(/[.,!?…]+$/, "");
      const settled = settledLength(running, now);
      running = now;
      if (now) onDraft(join(ended, now), (ended ? ended.length + 1 : 0) + settled);
    }
    sending = !bound;
  };

  const releaseScreen = holdScreenWakeLock();
  const end = () => {
    open = false;
    clearTimeout(limit);
    releaseScreen();
    document.removeEventListener("visibilitychange", onHidden);
    close();
  };
  const finish = () => {
    if (open) onEnded();
  };
  // iOS cuts the microphone in the background, so finish with what is there.
  const onHidden = () => {
    if (document.hidden) finish();
  };
  document.addEventListener("visibilitychange", onHidden);

  const take = (data: Float32Array<ArrayBuffer>) => {
    if (!open) return;
    clearTimeout(limit);
    limit = setTimeout(finish, SOUND_MS);
    blocks.push(data);
    levels.push(loudness(data));
    if (cutter.push(levels.at(-1)!, 1 / perSecond)) cut = blocks.length;
    void draft();
    if (silent !== (!cutter.heard && blocks.length >= SILENT_S * perSecond)) onSilent?.((silent = !silent));
    if (blocks.length >= LONGEST_S * perSecond) finish();
  };
  // Later, as the caller can hear of it only once it has the recorder.
  onOver = () => setTimeout(finish);
  for (const track of stream?.getAudioTracks() ?? []) track.onended = finish;
  onBlock = take;
  early.forEach(take);
  if (over) onOver();

  return {
    levels,
    cancel: () => {
      cancelled = true;
      end();
    },
    stop: () => {
      end();
      if (!cutter.heard || blocks.length < SHORTEST_S * perSecond) return null;
      if (cutter.spoke || cut !== null) pieces.push({ sound: blocks.slice(from) });
      const hearAll = async (bound: SpeechPolicy): Promise<SpeechText> => {
        // Heard whole, words at the cuts come out better than in the pieces.
        if (bound.live) return hear(blocks, bound);
        // A cloud provider bills each second it hears, so it gets only what has no text yet.
        const unsent = pieces.filter((piece) => !piece.answer);
        unsent.forEach((piece) => hearPiece(piece, bound));
        const texts: string[] = [];
        for (const piece of pieces) {
          let answer = await piece.answer!;
          // A failed piece goes once more, one at a time, since the Daemon takes only a few at once. If only its
          // answer was lost, that bills it twice.
          if (!answer.ok && !unsent.includes(piece)) answer = await hearPiece(piece, bound);
          if (!answer.ok) return answer;
          if (answer.text) texts.push(answer.text);
        }
        return { ok: true, text: texts.join(" ") };
      };
      return async () => {
        const bound = await (asked ??= policy());
        const answer: SpeechText = bound ? await hearAll(bound) : { ok: false, code: null, message: null };
        // Try again may go to another provider: the user asked for it.
        if (!answer.ok) asked = null;
        return answer;
      };
    },
  };
}
