import { fetchSettings, fetchSound } from "./api";
import { onSettingsChanged } from "./settingsEvents";

export type SoundEvent = "approval" | "waiting" | "idle" | "error";

interface SoundSettings {
  enabled?: boolean;
  browser_enabled?: boolean;
  browser_volume?: number;
  browser_scope?: "all" | "other_sessions" | "hidden_tab";
  browser_approval_enabled?: boolean;
  browser_waiting_enabled?: boolean;
  browser_idle_enabled?: boolean;
  browser_error_enabled?: boolean;
}

const SETTINGS_KEYS = [
  "enabled",
  "browser_enabled",
  "browser_volume",
  "browser_scope",
  "browser_approval_enabled",
  "browser_waiting_enabled",
  "browser_idle_enabled",
  "browser_error_enabled",
] as const;

let cachedSettings: SoundSettings | null = null;
let cachedSettingsAt = 0;
const SETTINGS_TTL_MS = 30_000;

const buffers = new Map<SoundEvent, Promise<AudioBuffer | null>>();

// Bumped on every clear, so a read started before a save cannot re-cache the old value.
let cacheGeneration = 0;

export function clearSoundCache(): void {
  cacheGeneration++;
  cachedSettings = null;
  cachedSettingsAt = 0;
  buffers.clear();
}

// A saved setting applies to the next sound, not after the cache expires.
onSettingsChanged(clearSoundCache);

async function loadSettings(): Promise<SoundSettings | null> {
  const now = Date.now();
  if (cachedSettings && now - cachedSettingsAt < SETTINGS_TTL_MS) {
    return cachedSettings;
  }
  const generation = cacheGeneration;
  const data = await fetchSettings();
  const raw = data?.sound as Record<string, unknown> | undefined;
  let sound: SoundSettings | null = null;
  if (raw) {
    const picked: Record<string, unknown> = {};
    for (const key of SETTINGS_KEYS) picked[key] = raw[key];
    sound = picked as SoundSettings;
  }
  if (generation === cacheGeneration) {
    cachedSettings = sound;
    cachedSettingsAt = now;
  }
  return sound;
}

/** Safari's say over how the page's sound gets along with other apps. */
const audioSession = () => (navigator as { audioSession?: { type: string } }).audioSession;
const setType = (type: "ambient" | "auto") => {
  const session = audioSession();
  if (session) session.type = type;
};

// One context for the page: browsers start it suspended until a user gesture, and once resumed it stays unlocked,
// where each new <audio> element would need its own gesture on iOS. On iOS a running one can pause the music of
// other apps unless the page says "ambient", so in Safari it runs only for a chime, or for the gesture that unlocks it.
interface PageSound {
  context: AudioContext;
  /** Chimes and gestures that need it to run now. */
  uses: number;
  unlocked: boolean;
}
let page: PageSound | null = null;
/** While a recording runs the page makes no sound of its own. */
let held = false;
/** How many others record, which fails as "ambient". */
let recorders = 0;
const UNLOCK_EVENTS = ["pointerdown", "keydown", "touchend"] as const;

function pageSound(): PageSound | null {
  if (!held && !page && globalThis.AudioContext)
    page = { context: new globalThis.AudioContext(), uses: 0, unlocked: false };
  return page;
}

// A resume outside a gesture settles soon when the page was unlocked earlier, and never when it was not.
const RESUME_WAIT_MS = 1000;
/** So that the end of a chime is still heard. */
const TAIL_MS = 500;

/** Runs the page's sound until `end`, and resolves whether it does. */
async function start(sound: PageSound): Promise<boolean> {
  sound.uses++;
  if (!recorders) setType("ambient");
  // Also when it runs: the last chime may be suspending it.
  const resumed = sound.context.resume().then(
    () => true,
    () => false,
  );
  sound.unlocked = await Promise.race([
    resumed,
    new Promise<boolean>((r) => setTimeout(() => r(false), RESUME_WAIT_MS)),
  ]);
  return sound.unlocked;
}

function end(sound: PageSound): void {
  if (--sound.uses || sound !== page || !audioSession()) return;
  void sound.context.suspend().catch(() => {});
  setType("auto");
}

function unlock(): void {
  const sound = pageSound();
  if (!sound || sound.context.state === "running" || (sound.unlocked && audioSession())) return;
  void start(sound).then(() => end(sound));
}

/**
 * Closes the page's sound for a recording, and unlocks a new one after it. WebKit lets go of a sound session only with
 * the page's last context, so one that iOS cut in the background could stay dead for the recording too.
 */
export function holdSounds(on: boolean): void {
  held = on;
  if (!on) return unlock();
  void page?.context.close().catch(() => {});
  page = null;
  setType("auto");
}

/** Leaves the kind of sound alone while something else on the page records, until the returned call. */
export function leaveSoundType(): () => void {
  recorders++;
  setType("auto");
  return () => void recorders--;
}

if (typeof window !== "undefined") {
  for (const type of UNLOCK_EVENTS) window.addEventListener(type, unlock, { capture: true, passive: true });
}

function loadBuffer(ctx: AudioContext, event: SoundEvent): Promise<AudioBuffer | null> {
  const cached = buffers.get(event);
  if (cached) return cached;
  const load = (async () => {
    const bytes = await fetchSound(event);
    if (!bytes) return null;
    try {
      return await ctx.decodeAudioData(bytes);
    } catch {
      return null;
    }
  })();
  buffers.set(event, load);
  // A failed load is retried by the next sound.
  void load.then((buffer) => {
    if (!buffer && buffers.get(event) === load) buffers.delete(event);
  });
  return load;
}

const blockedListeners = new Set<() => void>();
let blockedReported = false;

/** Calls `listener` the first time this page cannot play a sound until the user interacts with it. */
export function onSoundBlocked(listener: () => void): () => void {
  blockedListeners.add(listener);
  return () => void blockedListeners.delete(listener);
}

function reportBlocked(): void {
  if (blockedReported) return;
  blockedReported = true;
  for (const listener of blockedListeners) listener();
}

export interface SoundContext {
  /** Sessions the sound is for; it plays while any of them is in scope. A function is read again after each wait. */
  sessionIds?: readonly string[] | (() => readonly string[]);
  /** Reads the session open in this tab now, since it can change while a sound loads. */
  activeSessionId?: () => string | null;
  /** Whether the sound is still wanted, read again after each wait; a session can be hidden while it loads. */
  wanted?: () => boolean;
}

function inScope(sound: SoundSettings, { sessionIds, activeSessionId, wanted }: SoundContext): boolean {
  if (wanted && !wanted()) return false;
  switch (sound.browser_scope) {
    case "other_sessions": {
      const active = activeSessionId?.();
      const ids = typeof sessionIds === "function" ? sessionIds() : sessionIds;
      return !ids?.length || ids.some((id) => id !== active);
    }
    case "hidden_tab":
      return document.hidden;
    default:
      return true;
  }
}

/** Resolves true when the sound started playing. A settings save or cache clear mid-way drops it. */
export async function playSoundFor(event: SoundEvent, context: SoundContext = {}): Promise<boolean> {
  const generation = cacheGeneration;
  const sound = await loadSettings();
  if (generation !== cacheGeneration) return false;
  if (!sound || !sound.enabled || sound.browser_enabled === false) return false;
  if (sound[`browser_${event}_enabled` as const] === false || !inScope(sound, context)) return false;
  const mine = pageSound();
  if (!mine) return false;
  const buffer = await loadBuffer(mine.context, event);
  // The tab may have come back to the foreground while the sound loaded, or a recording closed the context.
  if (!buffer || mine !== page || generation !== cacheGeneration || !inScope(sound, context)) return false;
  const unlocked = await start(mine);
  // A recording may have closed it meanwhile, which no tap undoes.
  const wanted = generation === cacheGeneration && inScope(sound, context) && mine === page;
  if (!wanted || !unlocked) {
    end(mine);
    if (wanted) reportBlocked();
    return false;
  }
  const ctx = mine.context;
  const gain = ctx.createGain();
  gain.gain.value = typeof sound.browser_volume === "number" ? Math.max(0, sound.browser_volume) : 1.0;
  gain.connect(ctx.destination);
  const source = ctx.createBufferSource();
  source.buffer = buffer;
  source.connect(gain);
  source.start();
  // By the clock, since an interrupted context never says that the sound ended.
  setTimeout(() => end(mine), buffer.duration * 1000 + TAIL_MS);
  return true;
}

// The status sound for a Waiting session would repeat the approval chime that just played.
const APPROVAL_DEDUPE_MS = 15_000;
const lastApprovalChimeAt = new Map<string, number>();

export function noteApprovalChime(sessionId: string, now: number = Date.now()): void {
  lastApprovalChimeAt.set(sessionId, now);
}

export function approvalChimedRecently(sessionId: string, now: number = Date.now()): boolean {
  const at = lastApprovalChimeAt.get(sessionId);
  return at !== undefined && now - at < APPROVAL_DEDUPE_MS;
}
