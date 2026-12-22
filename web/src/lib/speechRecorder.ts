// Turns the microphone into text through the Daemon: drafts while the user speaks, then the final text at Stop.

import { transcribeSpeech, type SpeechText } from "./api";
// Served as a file, since the page's policy allows no inline script.
import workletUrl from "./speechWorklet.js?url&no-inline";
import { holdScreenWakeLock } from "./wakeLock";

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
/** A microphone just opened is stuck when no block comes for this long: one takes a twentieth of a second. The second
 *  one may be slow, such as a headset that connects. */
const STUCK_MS = [2000, 5000] as const;
/** The same in a recording, for nothing but zeros or no more blocks. A headset muted by its own switch, or that sends
 *  zeros for a quiet room, can look so too: the second one gets time until somebody speaks. */
const DEAD_MS = [2000, 6000] as const;
/** This long for each step of the opening that waits for nobody's answer. */
const STEP_MS = 5000;
/** Opening longer than this is worth a word to the user. It is no limit: iOS may be asking for the permission. */
const SLOW_MS = 8000;

/** Tells iOS that the page records, or no longer does. Told only by the microphone, it changes the kind of sound while
 *  the page's sound is already starting, and WebKit then answers no later request before that one. Safari only. */
const recording = (on: boolean) => {
  const { audioSession } = navigator as { audioSession?: { type: string } };
  if (audioSession) audioSession.type = on ? "play-and-record" : "auto";
};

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
  /** The recording ended without `stop`: too long, the app went to the background, the microphone is gone. */
  onEnded: () => void;
  /** No sound came at all, also not after the microphone was opened anew. The recording is over. */
  onNoSound?: (why: NoSound) => void;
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

/** The microphone is allowed and open, but no sound comes from it. */
export class NoSound extends Error {
  constructor() {
    super("The microphone sends no sound. If it stays so, close the app and open it again.");
  }
}

/** WebKit can turn the microphone on and never hand it over. */
const inTime = <T>(step: Promise<T>) => {
  let limit: ReturnType<typeof setTimeout>;
  const late = new Promise<never>((_, reject) => (limit = setTimeout(() => reject(new NoSound()), STEP_MS)));
  return Promise.race([step, late]).finally(() => clearTimeout(limit));
};

let inUse = false;
/** Whether something in this dashboard records: one microphone serves one text field at a time. */
export const microphoneInUse = () => inUse;

/**
 * Opens the microphone, and resolves once sound comes from it. Call it inside the tap: iOS starts sound only from one.
 * Rejects with a message for the user.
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
  { onDraft, onSilent, onEnded, onNoSound }: RecorderEvents,
): Promise<Recorder> {
  if (!navigator.mediaDevices) throw new Error("The microphone needs https. Open aoe over its https address.");
  if (inUse) throw new Error("Another recording is still running.");
  recording(true);
  let context: AudioContext | null = new AudioContext();
  let asked: Promise<SpeechPolicy | null> | null = policy();
  let stream: MediaStream | undefined;
  let node!: AudioWorkletNode;
  let closed = false;
  inUse = true;
  /** Closes what is open, for good or before it is opened anew. */
  const release = () => {
    stream?.getTracks().forEach((track) => track.stop());
    context?.close().catch(() => {});
    context = null;
  };
  const close = () => {
    // Before the microphone is let go: until then iOS may keep the sound of other apps down.
    if (!closed) recording(false);
    release();
    if (closed) return;
    closed = true;
    inUse = false;
  };
  /** After each wait: what came too late is closed too. */
  const stillWanted = () => {
    if (!closed) return;
    release();
    throw new DOMException("", "AbortError");
  };
  /** What came before the recording began. */
  let early: Float32Array<ArrayBuffer>[] = [];
  const openSound = async (allowed = false) => {
    early = [];
    const handed = navigator.mediaDevices.getUserMedia({
      audio: { channelCount: 1, echoCancellation: true, noiseSuppression: true, autoGainControl: true },
    });
    const opened = handed.then((late) => {
      stream = late;
      stillWanted();
    });
    await (allowed ? inTime(opened) : opened);
    // The first one was made in the tap. A later one comes after the microphone: only a page that records may start
    // sound without a tap.
    const mine = (context ??= new AudioContext());
    await inTime(mine.audioWorklet.addModule(workletUrl));
    stillWanted();
    node = new AudioWorkletNode(mine, "aoe-speech");
    node.port.onmessage = ({ data }: MessageEvent<Float32Array<ArrayBuffer>>) => void early.push(data);
    // It puts out silence; only a connected node runs in every browser.
    mine.createMediaStreamSource(stream!).connect(node).connect(mine.destination);
  };
  /** Whether sound comes; null when the page went to the background meanwhile, where iOS cuts the microphone. */
  const sounds = async (ms: number) => {
    for (let waited = 0; waited < ms; waited += 25) {
      // Never waited for: iOS leaves it pending while it interrupts the sound.
      if (waited % 1000 === 0) context?.resume().catch(() => {});
      await new Promise((done) => setTimeout(done, 25));
      stillWanted();
      if (document.hidden) return null;
      if (early.length && stream!.getAudioTracks().every((track) => !track.muted && track.readyState !== "ended"))
        return true;
    }
    return false;
  };
  /** Whether all of it was opened a second time, without the user. That happens once. */
  let anew = false;
  /**
   * iOS can leave the sound dead after its permission prompt or a time in the background, with a context that says it
   * runs. Then all of it is built once more, when the page is in sight.
   */
  const openAgain = async () => {
    if (document.hidden) recording(false);
    release();
    if (document.hidden) {
      await new Promise<void>((shown) => document.addEventListener("visibilitychange", () => shown(), { once: true }));
      stillWanted();
      recording(true);
      return openAgain();
    }
    try {
      await openSound(true);
    } catch (e) {
      // What the user can do is the same where the browser refused it.
      throw closed ? e : new NoSound();
    }
  };
  signal.addEventListener("abort", close);
  let slow = false;
  const slowly = setTimeout(() => !closed && onSilent?.((slow = true)), SLOW_MS);
  try {
    context.resume().catch(() => {});
    await openSound();
    for (let came = await sounds(STUCK_MS[0]); !came; came = await sounds(STUCK_MS[anew ? 1 : 0])) {
      if (came === false) {
        if (anew) throw new NoSound();
        anew = true;
      }
      await openAgain();
    }
  } catch (e) {
    close();
    if (e instanceof NoSound) throw e;
    throw new Error(REFUSED[(e as Error).name] ?? "The microphone did not open.", { cause: e });
  } finally {
    clearTimeout(slowly);
    signal.removeEventListener("abort", close);
  }
  if (slow) onSilent?.(false);

  let rate = context.sampleRate;
  let perSecond = rate / BLOCK;
  const blocks: Float32Array<ArrayBuffer>[] = [];
  const levels: number[] = [];
  let cutter = new PauseCutter();
  /** When the microphone was opened, or last sent anything but zeros. */
  let alive = 0;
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
    clearInterval(watch);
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

  /** Opens the microphone anew once, in the same recording: nothing was heard in it yet, so nothing is lost. */
  let reviving = false;
  const revive = async () => {
    if (reviving || !open) return;
    reviving = true;
    try {
      if (anew) throw new NoSound();
      anew = true;
      node.port.onmessage = null;
      await openAgain();
      if (!(await sounds(STUCK_MS[1]))) throw new NoSound();
      rate = context!.sampleRate;
      perSecond = rate / BLOCK;
      blocks.length = 0;
      cutter = new PauseCutter();
      attach();
    } catch (e) {
      if (!open) return;
      end();
      onNoSound?.(e as NoSound);
    } finally {
      reviving = false;
    }
  };
  const take = (data: Float32Array<ArrayBuffer>) => {
    if (!open) return;
    blocks.push(data);
    if (data.some(Boolean)) alive = Date.now();
    levels.push(loudness(data));
    if (cutter.push(levels.at(-1)!, 1 / perSecond)) cut = blocks.length;
    void draft();
    if (silent !== (!cutter.heard && blocks.length >= SILENT_S * perSecond)) onSilent?.((silent = !silent));
    if (blocks.length >= LONGEST_S * perSecond) finish();
  };
  const attach = () => {
    alive = Date.now();
    for (const track of stream!.getAudioTracks()) track.onended = () => (cutter.heard ? finish() : void revive());
    node.port.onmessage = ({ data }: MessageEvent<Float32Array<ArrayBuffer>>) => take(data);
    early.forEach(take);
  };
  attach();
  // By the clock, since a dead microphone may send no block to notice it by.
  const watch = setInterval(() => {
    if (!cutter.heard && Date.now() - alive >= DEAD_MS[anew ? 1 : 0]) void revive();
  }, 250);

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
