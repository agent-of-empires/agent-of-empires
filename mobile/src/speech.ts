import type { Server } from "./servers.ts";

/**
 * One server can turn speech into text for others. The app carries the sound from the page that records to the page of
 * the server that was chosen, which asks its own Daemon with its own sign-in. No key and no sign-in moves.
 *
 * This file alone decides who may ask whom. A page may use the chosen server
 * - only while the user has it switched on, and never the other way round,
 * - only while the app is in front and shows that page,
 * - only to learn whether speech is there and to turn a recording into text (`speechScript` knows no other route),
 * - only with the speech server or provider the user allowed (`by`),
 * - only in the dashboard's own sound format, and within MAX_SOUND, MAX_OPEN and LIMITS.
 * It gets the text on one line, or one of the app's own sentences (`PROBLEMS`), and nothing else the chosen server said.
 */
export interface Sharing {
  /** The origin of the server that does it for others. Null: each server's own. */
  from: string | null;
  /** The origins it was switched on for. */
  on: string[];
  /** What that server uses for speech, as the user last allowed it (`OwnSpeech.by`). Null: not allowed yet. */
  by: string | null;
}

export const EACH_ITS_OWN: Sharing = { from: null, on: [], by: null };

export const sharesTo = ({ from, on }: Sharing, origin: string) =>
  from !== null && from !== origin && on.includes(origin);

/** Another server starts with every switch off: a yes to one server is none to the next. */
export const chooseServer = (sharing: Sharing, from: string | null, by: string | null): Sharing =>
  from === sharing.from ? sharing : { from, on: [], by };

export const allowSpeech = (sharing: Sharing, by: string): Sharing => ({ ...sharing, by });

export const switchServer = ({ from, on, by }: Sharing, origin: string, isOn: boolean): Sharing => ({
  from,
  on: [...on.filter((o) => o !== origin), ...(isOn && from !== null && from !== origin ? [origin] : [])],
  by,
});

/** Without servers that left the list: one that is added again starts switched off. */
export function keepListed({ from, on, by }: Sharing, servers: readonly Server[]): Sharing {
  const listed = (origin: string) => servers.some((s) => s.origin === origin);
  return from !== null && listed(from) ? { from, on: on.filter((o) => o !== from && listed(o)), by } : EACH_ITS_OWN;
}

/**
 * What was stored, without servers that left the list. `store` gets it when that changed something, or a yes that was
 * dropped here would be back at the next start once its server is added again.
 */
export function readStoredSharing(
  json: string | null,
  servers: readonly Server[],
  store: (json: string) => void,
): Sharing {
  if (json === null) return EACH_ITS_OWN;
  let sharing = EACH_ITS_OWN;
  try {
    const { from, on, by } = JSON.parse(json) as Partial<Record<keyof Sharing, unknown>>;
    if (typeof from === "string" && Array.isArray(on)) {
      const known = typeof by === "string" ? by : null;
      sharing = keepListed({ from, on: on.filter((o) => typeof o === "string"), by: known }, servers);
    }
  } catch {
    // Broken: each server's own.
  }
  const kept = JSON.stringify(sharing);
  if (kept !== json) store(kept);
  return sharing;
}

/** As the Daemon's own limit (src/server/speech.rs), in base64. */
export const MAX_SOUND = Math.ceil((10 * 1024 * 1024 * 4) / 3) + 4;
/** The Daemon works on two at once, for its own page too. More wait here: Try again can send a recording in many pieces. */
const MAX_OPEN = 2;
const MAX_TEXT = 100_000;
const WINDOW_MS = 10 * 60_000;
const DAY_MS = 24 * 60 * 60_000;
/**
 * Seconds of sound for each pair of servers, in ten minutes and in a day; a request counts as one second at least. With
 * a speech server that costs nothing the same words are heard again about each second, up to 30 seconds of them.
 * Otherwise each second is paid for: 16 minutes in ten, so three whole recordings. A day is four hours of speaking or
 * more.
 */
export const LIMITS = {
  free: { window: 12_500, day: 300_000 },
  paid: { window: 960, day: 14_400 },
};
/** Of any kind, in ten minutes. */
const MAX_REQUESTS = 900;
/** Loading and answering together stay below the 15 seconds the dashboard waits. */
const STATUS_LIMIT_MS = 6_000;
/** The Daemon waits two minutes for the speech server, and a long recording takes a while to arrive. */
const TEXT_LIMIT_MS = 180_000;

export const PROBLEMS = {
  "no-answer": (name: string) => `${name} does not answer. Is it on?`,
  "signed-out": (name: string) => `You are signed out on ${name}. Sign in there, then try again.`,
  loading: (name: string) => `${name} is still loading. Try again in a moment.`,
  "not-set-up": (name: string) => `Speech is not set up on ${name}.`,
  refused: (name: string) => `${name} does not allow speech.`,
  old: (name: string) => `${name} needs a newer aoe for speech.`,
  busy: (name: string) => `${name} is busy with earlier recordings. Try again in a moment.`,
  "speech-off": (name: string) => `The speech server that ${name} uses does not answer.`,
  failed: (name: string) => `${name} could not turn this into text.`,
  changed: () => "The app's speech setting was changed in the meantime. Try again to use the new one.",
  "new-speech": (name: string) =>
    `${name} uses a speech server or provider you have not allowed yet. Allow it in the app: This app, in Settings or in the list of servers, then Speech.`,
  hidden: () => "This page was not in front. Try again.",
  interrupted: () => "The app was interrupted. Try again.",
  "too-long": () => "The recording is too long.",
  "wrong-sound": () => "The app does not know this kind of recording. Update the app, or aoe on this server.",
  "still-busy": () => "Still busy with the last recordings. Try again in a moment.",
  "too-much": () => "Too many recordings in a short time. Try again in a few minutes.",
  "too-much-today": (name: string) =>
    `That is all the speech the app lets ${name} do for this server in a day. Try again tomorrow.`,
};
export type Problem = keyof typeof PROBLEMS;

/** What a server uses for speech. */
export interface OwnSpeech {
  provider: string;
  /** Names what hears the sound, to notice when that changes. */
  by: string;
  /** Where its own speech server is. */
  host: string;
  /** Costs nothing as far as can be known, so the words still being said may go out again about each second. */
  free: boolean;
}

/** As the Daemon judges it for plain http (`is_private` in src/server/speech.rs). */
function isPrivate(host: string): boolean {
  const ip = /^(\d+)\.(\d+)\.\d+\.\d+$/.exec(host);
  if (ip) {
    const [a, b] = [Number(ip[1]), Number(ip[2])];
    return a === 127 || a === 10 || (a === 172 && b >= 16 && b < 32) || (a === 192 && b === 168) || isTailnet(a, b);
  }
  if (host.startsWith("[")) return host === "[::1]" || /^\[f[cd]/.test(host);
  return !host.includes(".") || /\.(local|lan|internal|home\.arpa|ts\.net)$/.test(host);
}
const isTailnet = (a: number, b: number) => a === 100 && b >= 64 && b < 128;

/** A typed address can also be a paid service. A private one is the user's own; a key there says nothing about cost. */
export function readOwnSpeech(value: unknown): OwnSpeech | null {
  const { provider, address } = (value ?? {}) as Partial<Record<string, unknown>>;
  if (typeof provider !== "string") return null;
  let host = "";
  try {
    host = new URL(String(address)).hostname.toLowerCase();
  } catch {
    // Not known, so not free either.
  }
  const by = `${provider} ${String(address)}`.slice(0, 300);
  return { provider, by, host, free: provider === "own" && host !== "" && isPrivate(host) };
}

const CLOUD: Record<string, string> = { openai: "OpenAI", elevenlabs: "ElevenLabs", xai: "xAI" };

/** One line in the app's own words: a server may call its model whatever it likes. */
export function describeSpeech(seen: OwnSpeech | Problem | undefined): string {
  if (seen === undefined) return "Asking";
  if (typeof seen === "object") {
    if (Object.hasOwn(CLOUD, seen.provider)) return `${CLOUD[seen.provider]}, paid`;
    if (seen.provider !== "own") return "A provider this app does not know";
    const text = `Speech server at ${seen.host.replace(/[^a-z0-9.:[\]-]/g, "?")}`;
    return text.length > 60 ? `${text.slice(0, 59)}…` : text;
  }
  switch (seen) {
    case "not-set-up":
      return "Has no speech of its own";
    case "signed-out":
      return "Signed out";
    case "refused":
      return "Allows no speech";
    case "old":
      return "Needs a newer aoe";
    default:
      return "Does not answer";
  }
}

const BASE64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/** The seconds in a recording, or null when it is not in the one format the dashboard makes (speechRecorder.ts). In
 *  another one the same bytes can hold hours, and a provider bills by the second. */
export function secondsOf(sound: string): number | null {
  const head: number[] = [];
  for (let i = 0; i < 60; i += 4) {
    const [a, b, c, d] = [0, 1, 2, 3].map((n) => BASE64.indexOf(sound.charAt(i + n) || "="));
    if (a! < 0 || b! < 0 || c! < 0 || d! < 0) return null;
    head.push((a! << 2) | (b! >> 4), ((b! & 15) << 4) | (c! >> 2), ((c! & 3) << 6) | d!);
  }
  const word = (at: number) => String.fromCharCode(...head.slice(at, at + 4));
  const number = (at: number, bytes: number) =>
    head.slice(at, at + bytes).reduceRight((sum, byte) => sum * 256 + byte, 0);
  const bytes = (sound.length / 4) * 3 - (/=*$/.exec(sound.slice(-2))?.[0].length ?? 0);
  const known =
    word(0) === "RIFF" &&
    number(4, 4) === bytes - 8 &&
    word(8) === "WAVE" &&
    word(12) === "fmt " &&
    // Uncompressed, one channel, 16,000 times a second, 16 bits.
    number(16, 4) === 16 &&
    number(20, 2) === 1 &&
    number(22, 2) === 1 &&
    number(24, 4) === 16_000 &&
    number(28, 4) === 32_000 &&
    number(32, 2) === 2 &&
    number(34, 2) === 16 &&
    word(36) === "data" &&
    number(40, 4) === bytes - 44;
  return known ? (bytes - 44) / 32_000 : null;
}

/** On one line: a line break can end a command in a terminal, and the others can hide what the text says. */
export const onOneLine = (text: string) =>
  text.replace(/[\u0000-\u001f\u007f-\u009f\u2028\u2029\u202a-\u202e\u2066-\u2069]+ ?/g, " ").trim();

/** What a page asks the app. */
export type SpeechRequest =
  { id: string; ask: "status" } | { id: string; ask: "text"; offer: string; sound: string; hints: string };

/** What the app answers. Null: the app has no part in it, and the page uses its own server. */
export type SpeechReply =
  null | { offer: string; name: string; live: boolean } | { text: string } | { problem: Problem; message: string };

export function readSpeechRequest(message: Record<string, unknown>): SpeechRequest | null {
  const { id, ask, offer, sound, hints } = message;
  if (typeof id !== "string") return null;
  if (ask === "status") return { id, ask };
  if (ask !== "text" || typeof offer !== "string" || typeof sound !== "string") return null;
  // It becomes a header.
  const plain = typeof hints === "string" && hints.length <= 4000 && /^[\x21-\x7e]*$/.test(hints) ? hints : "";
  return { id, ask, offer, sound, hints: plain };
}

/** The page of the chosen server: what it is told to do, and what came of it. */
export type LendRequest = { ask: "status" } | { ask: "text"; provider: string; sound: string; hints: string };
export type PageState = "loading" | "ready" | "signed-out" | "no-answer";

const isProblem = (value: unknown): value is Problem => typeof value === "string" && Object.hasOwn(PROBLEMS, value);

export interface Phone {
  sharing: () => Sharing;
  servers: () => readonly Server[];
  /** The server whose page is on the screen. */
  shown: () => string | null;
  /** Resolves once the app is in front. */
  inFront: () => Promise<void>;
  /** Runs `lend` in the page of a server. */
  lend: (origin: string, id: string, request: LendRequest) => void;
  /** Loads a page again that never loaded. */
  retry: (origin: string) => void;
  /** Keeps the day's seconds over a restart of the app. */
  storeDays: (json: string) => void;
}

/** The seconds of sound since the day began. */
interface Day {
  since: number;
  seconds: number;
}

interface Offer {
  id: string;
  from: string;
  /** Null while the chosen server has not said it, or the user has not allowed it. */
  own: OwnSpeech | null;
  problem: Problem | null;
}

const newId = () => Array.from({ length: 3 }, () => Math.random().toString(36).slice(2)).join("");

export class SpeechDesk {
  private phone: Phone;
  private pages = new Map<string, PageState>();
  private watchers = new Set<() => void>();
  private waiting = new Map<string, { origin: string; done: (answer: unknown) => void }>();
  /** The last offer to each page. */
  private offers = new Map<string, Offer>();
  private queues = new Map<string, { open: number; held: number; next: ((go: boolean) => void)[] }>();
  private spent = new Map<string, { at: number; seconds: number }[]>();
  private days: Record<string, Day> = {};
  private looks = new Map<string, Promise<OwnSpeech | Problem>>();
  private absences = 0;

  constructor(phone: Phone) {
    this.phone = phone;
  }

  /** The day's seconds from before a restart. */
  remember(days: string | null) {
    try {
      for (const [pair, day] of Object.entries(JSON.parse(days ?? "{}") as Record<string, Partial<Day> | null>)) {
        if (typeof day?.since === "number" && typeof day.seconds === "number") {
          this.days[pair] = { since: day.since, seconds: day.seconds };
        }
      }
    } catch {
      // Broken: the day begins again.
    }
  }

  /** What a server's page last said about itself. "loading" also ends what it was working on. */
  pageIs(origin: string, state: PageState) {
    this.pages.set(origin, state);
    if (state === "loading") {
      for (const { origin: asked, done } of [...this.waiting.values()]) {
        if (asked === origin) done({ problem: "interrupted" });
      }
      // Nobody waits any more for what the page asked before.
      this.offers.delete(origin);
      // The page that waited for these is gone.
      this.queues
        .get(origin)
        ?.next.splice(0)
        .forEach((next) => next(false));
    }
    this.watchers.forEach((look) => look());
  }

  forget(origin: string) {
    this.pageIs(origin, "loading");
    this.pages.delete(origin);
    this.days = Object.fromEntries(Object.entries(this.days).filter(([pair]) => !pair.split(" ").includes(origin)));
    this.phone.storeDays(JSON.stringify(this.days));
  }

  /** The app went to the background, where iOS stops both pages. */
  left() {
    this.absences++;
  }

  /** The answer from a page that `lend` ran in. */
  answered(origin: string, id: unknown, answer: unknown) {
    const call = this.waiting.get(String(id));
    if (call?.origin === origin) call.done(answer);
  }

  /** What a server uses for speech. Everyone who asks meanwhile shares one question. */
  look(origin: string): Promise<OwnSpeech | Problem> {
    const running = this.looks.get(origin);
    if (running) return running;
    const look = this.ask(origin).finally(() => this.looks.delete(origin));
    this.looks.set(origin, look);
    return look;
  }

  private async ask(origin: string): Promise<OwnSpeech | Problem> {
    const problem = await this.reach(origin);
    if (problem) return problem;
    const answer = await this.call(origin, { ask: "status" }, STATUS_LIMIT_MS);
    return isProblem(answer.problem) ? answer.problem : (readOwnSpeech(answer.own) ?? "failed");
  }

  handle(origin: string, request: SpeechRequest): Promise<SpeechReply> {
    return request.ask === "status" ? this.status(origin) : this.text(origin, request);
  }

  private name = (origin: string | null) => this.phone.servers().find((s) => s.origin === origin)?.name ?? "The server";

  private chosenFor(asking: string): string | null {
    const sharing = this.phone.sharing();
    return sharesTo(sharing, asking) ? sharing.from : null;
  }

  private async status(asking: string): Promise<SpeechReply> {
    if (!this.chosenFor(asking)) return null;
    await this.phone.inFront();
    const from = this.chosenFor(asking);
    if (!from) return null;
    // A page behind another one learns that speech is there, and neither where nor whether it works.
    const hidden = this.phone.shown() !== asking;
    const seen = hidden ? "hidden" : (this.spend(asking, from, 0, true) ?? (await this.look(from)));
    if (this.chosenFor(asking) !== from) return this.status(asking);
    const allowed = typeof seen !== "object" || seen.by === this.phone.sharing().by;
    const own = typeof seen === "object" && allowed ? seen : null;
    const problem = typeof seen === "string" ? seen : allowed ? null : "new-speech";
    const last = this.offers.get(asking);
    let offer: Offer = { id: `aoe-app-${newId()}`, from, own, problem };
    if (last?.own && last.from === from) {
      // The same name for the same thing, or a second look would end a recording that still runs.
      if (last.own.by === own?.by) offer = { ...offer, id: last.id };
      else if (problem && problem !== "new-speech" && last.own.by === this.phone.sharing().by) offer = last;
    }
    this.offers.set(asking, offer);
    // A page that knows of no live text sends each second once, which is right for any server.
    return { offer: offer.id, name: hidden ? "Another server" : this.name(from), live: offer.own?.free ?? false };
  }

  private async text(
    asking: string,
    { offer: id, sound, hints }: SpeechRequest & { ask: "text" },
  ): Promise<SpeechReply> {
    await this.phone.inFront();
    const offer = this.offers.get(asking);
    const refuse = (problem: Problem) => ({ problem, message: PROBLEMS[problem](this.name(offer?.from ?? null)) });
    if (!offer || offer.id !== id) return refuse("changed");
    const allowed = () => this.isAllowed(asking, offer);
    if (sound.length > MAX_SOUND) return refuse("too-long");
    const seconds = secondsOf(sound);
    if (seconds === null) return refuse("wrong-sound");
    const done = await this.turn(asking, sound.length);
    if (typeof done === "string") return refuse(done);
    try {
      // One that waited its turn while the app was away still goes out: from here on everything is looked at anew.
      await this.phone.inFront();
      const { absences } = this;
      const stopped = (): Problem | null => {
        if (this.offers.get(asking)?.id !== id) return "interrupted";
        if (!allowed()) return "changed";
        if (this.phone.shown() !== asking) return "hidden";
        return absences === this.absences ? null : "interrupted";
      };
      const before = stopped();
      if (before) return refuse(before);
      if (!offer.own) return refuse(offer.problem ?? "failed");
      // For each recording, as the chosen server's setup can change at any time.
      const seen = await this.ask(offer.from);
      const meanwhile = stopped();
      if (meanwhile) return refuse(meanwhile);
      if (typeof seen !== "object") return refuse(seen);
      if (seen.by !== offer.own.by) return refuse("new-speech");
      const over = this.spend(asking, offer.from, Math.max(1, seconds), offer.own.free);
      if (over) return refuse(over);
      const { provider } = offer.own;
      const answer = await this.call(offer.from, { ask: "text", provider, sound, hints }, TEXT_LIMIT_MS);
      // Switched off or removed while it worked.
      if (!allowed()) return refuse("changed");
      if (isProblem(answer.problem)) return refuse(answer.problem);
      return typeof answer.text === "string" ? { text: onOneLine(answer.text.slice(0, MAX_TEXT)) } : refuse("failed");
    } finally {
      done();
    }
  }

  /** Waits until fewer than MAX_OPEN recordings of a page are out. Too much sound waiting is refused. */
  private async turn(asking: string, size: number): Promise<(() => void) | Problem> {
    const queue = this.queues.get(asking) ?? { open: 0, held: 0, next: [] };
    this.queues.set(asking, queue);
    if (queue.open < MAX_OPEN) queue.open++;
    else {
      if (queue.held + size > MAX_SOUND) return "still-busy";
      queue.held += size;
      const go = await new Promise<boolean>((resolve) => queue.next.push(resolve));
      queue.held -= size;
      if (!go) return "interrupted";
    }
    return () => {
      const next = queue.next.shift();
      if (next) next(true);
      else queue.open--;
    };
  }

  private isAllowed(asking: string, { from, own }: Offer): boolean {
    return this.chosenFor(asking) === from && (!own || own.by === this.phone.sharing().by);
  }

  /** Counts a request, or says which limit it is over. */
  private spend(asking: string, from: string, seconds: number, free: boolean): Problem | null {
    const pair = `${asking} ${from} ${free ? "free" : "paid"}`;
    const limit = free ? LIMITS.free : LIMITS.paid;
    const now = Date.now();
    const recent = (this.spent.get(pair) ?? []).filter(({ at }) => at <= now && now - at < WINDOW_MS);
    this.spent.set(pair, recent);
    if (recent.length >= MAX_REQUESTS || recent.reduce((sum, r) => sum + r.seconds, seconds) > limit.window) {
      return "too-much";
    }
    const last = this.days[pair];
    const today = last && now >= last.since && now - last.since < DAY_MS ? last : { since: now, seconds: 0 };
    if (today.seconds + seconds > limit.day) return "too-much-today";
    recent.push({ at: now, seconds });
    const day = { since: today.since, seconds: today.seconds + seconds };
    this.days[pair] = day;
    // Once a minute of sound is enough: live text counts each second.
    if (Math.floor(day.seconds / 60) !== Math.floor(today.seconds / 60)) {
      this.phone.storeDays(JSON.stringify(this.days));
    }
    return null;
  }

  /** Waits a little for a page that is loading, so nothing is sent before its sign-in can go along. */
  private async reach(origin: string): Promise<Problem | null> {
    if (this.pages.get(origin) === "no-answer") this.phone.retry(origin);
    const state = () => this.pages.get(origin) ?? "loading";
    if (state() === "loading") {
      await new Promise<void>((resolve) => {
        const end = () => {
          clearTimeout(limit);
          this.watchers.delete(look);
          resolve();
        };
        const look = () => state() !== "loading" && end();
        const limit = setTimeout(end, STATUS_LIMIT_MS);
        this.watchers.add(look);
      });
    }
    const now = state();
    return now === "ready" ? null : now;
  }

  private async call(origin: string, request: LendRequest, limit: number): Promise<Record<string, unknown>> {
    const id = newId();
    const { absences } = this;
    const answer = await new Promise<unknown>((resolve) => {
      const late = setTimeout(() => resolve({ problem: "no-answer" }), limit);
      const done = (value: unknown) => {
        clearTimeout(late);
        resolve(value);
      };
      this.waiting.set(id, { origin, done });
      this.phone.lend(origin, id, request);
    });
    this.waiting.delete(id);
    const read = (typeof answer === "object" && answer ? answer : {}) as Record<string, unknown>;
    return read.problem === "no-answer" && absences !== this.absences ? { problem: "interrupted" } : read;
  }
}
