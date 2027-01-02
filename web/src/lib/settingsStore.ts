import { useSyncExternalStore } from "react";
import { fetchSettings, type SaveOutcome } from "./api";

type Settings = Record<string, unknown>;

export interface SettingsView {
  settings: Settings | null;
  saving: boolean;
  error: string | null;
}

/**
 * Per-profile settings kept outside any component, so an edit built after a remount sees the
 * edits still waiting on their PATCH, and saves of one profile reach the server in edit order.
 */
interface Unconfirmed {
  section: string;
  field: string;
  value: unknown;
  send: Send;
  attempts: number;
  /** Called once a fetch shows the edit saved, for a caller whose own confirmation came up empty. */
  onConfirmed?: () => void;
}

/** Writes the value it is given, which for `isMutedPlugins` is an add/remove patch, not the list on screen. */
type Send = (value: unknown) => Promise<SaveOutcome>;

/** Resends of an unconfirmed edit before it is left unresolved, still on screen, for the user to settle. */
const MAX_ATTEMPTS = 3;
const CONFIRM_ERROR = "Could not confirm";
export const UNCERTAIN_ERROR = `${CONFIRM_ERROR} the save, please check the value`;
export const REJECTED_ERROR = "Failed to save, please try again";
const PLUGIN_PREFIX = "plugin:";

const isMutedPlugins = (section: string, field: string) => section === "web" && field === "notify_muted_plugins";

/** Saved for every profile at once. A list is saved whole, so a stale copy of one would undo other edits. */
const isGlobal = (section: string, field: string) =>
  section.startsWith(PLUGIN_PREFIX) ||
  isMutedPlugins(section, field) ||
  (section === "skills" && field === "auto_propagate");

/** Plugin settings live under `plugins.<id>.settings` rather than a section of their own. */
function readField(settings: Settings, section: string, field: string): unknown {
  if (!section.startsWith(PLUGIN_PREFIX)) return (settings[section] as Settings | undefined)?.[field];
  const plugins = settings.plugins as Record<string, { settings?: Settings }> | undefined;
  return plugins?.[section.slice(PLUGIN_PREFIX.length)]?.settings?.[field];
}

function writeField(settings: Settings, section: string, field: string, value: unknown): Settings {
  if (!section.startsWith(PLUGIN_PREFIX)) {
    return { ...settings, [section]: { ...(settings[section] as Settings | undefined), [field]: value } };
  }
  const id = section.slice(PLUGIN_PREFIX.length);
  const plugins = (settings.plugins ?? {}) as Record<string, { settings?: Settings }>;
  const plugin = plugins[id] ?? {};
  return {
    ...settings,
    plugins: { ...plugins, [id]: { ...plugin, settings: { ...plugin.settings, [field]: value } } },
  };
}

interface Mirror {
  section: string;
  field: string;
  value: unknown;
  token: object;
}

interface Entry {
  view: SettingsView;
  /** Bumped by every edit and every settled save; a GET started before a bump is stale. */
  gen: number;
  pending: number;
  tail: Promise<unknown>;
  /** A save may have landed without the client knowing; reconcile once the queue drains. */
  needsReconcile: boolean;
  /**
   * Edits whose outcome is unknown. A late commit can still follow any fetch, so a fetched
   * value that differs from the intent never replaces it; only a matching one settles it.
   */
  unconfirmed: Map<string, Unconfirmed>;
  /** Global edits made under another profile that its save has not settled; laid over every GET. */
  mirrors: Map<string, Mirror>;
  fieldGen: Map<string, number>;
  /** Bumped when another profile's global edit of the field is mirrored in; a send queued before it is stale. */
  mirrorGen: Map<string, number>;
  loading: Promise<boolean>;
  afterDrain: (() => void)[];
  loadSeq: number;
}

type Switches = Map<string, boolean>;

/** Plugins switched in this window whose save is not settled: id to whether it is now muted. */
const switched: Switches = new Map();

function noteSwitches(before: unknown, after: unknown) {
  const was = (before as string[] | undefined) ?? [];
  const now = after as string[];
  for (const id of was) if (!now.includes(id)) switched.set(id, false);
  for (const id of now) if (!was.includes(id)) switched.set(id, true);
}

function withSwitches(list: unknown, switches: Switches): string[] {
  const ids = new Set((list as string[] | undefined) ?? []);
  for (const [id, muted] of switches) ids[muted ? "add" : "delete"](id);
  return [...ids];
}

/**
 * Another window may have saved the list since this one loaded it, so send only this window's switches.
 * `switches` are all those unsettled at the edit: the server drops an older save that arrives after this one.
 */
async function sendSwitches(profile: string, switches: Switches, send: Send) {
  const ids = (muted: boolean) => [...switches.keys()].filter((id) => switches.get(id) === muted);
  const outcome = await send({ add: ids(true), remove: ids(false) });
  // Show what the other window saved.
  entry(profile).needsReconcile = true;
  if (outcome !== "uncertain") {
    for (const [id, muted] of switches) if (switched.get(id) === muted) switched.delete(id);
  }
  return outcome;
}

const entries = new Map<string, Entry>();
const listeners = new Set<() => void>();

function entry(profile: string): Entry {
  let e = entries.get(profile);
  if (!e) {
    e = {
      view: { settings: null, saving: false, error: null },
      gen: 0,
      pending: 0,
      tail: Promise.resolve(),
      needsReconcile: false,
      unconfirmed: new Map(),
      mirrors: new Map(),
      fieldGen: new Map(),
      mirrorGen: new Map(),
      loading: Promise.resolve(false),
      afterDrain: [],
      loadSeq: 0,
    };
    entries.set(profile, e);
  }
  return e;
}

function publish(e: Entry, patch: Partial<SettingsView>) {
  e.view = { ...e.view, ...patch, saving: e.pending > 0 };
  for (const l of listeners) l();
}

export function useProfileSettings(profile: string): SettingsView {
  return useSyncExternalStore(
    (cb) => {
      listeners.add(cb);
      return () => listeners.delete(cb);
    },
    () => entry(profile).view,
  );
}

/**
 * An edit of a global value made under one profile is written into the other cached profiles
 * too. Bumping their `gen` makes a GET already in flight, even a first one with no
 * snapshot to mirror into, retry instead of landing a value that predates the edit, and the
 * edit is laid over any GET that still lands while the save is out. The returned function runs
 * once the save has an outcome: it releases only this edit's mirror and refetches, so a profile
 * returns to the server's value plus whatever other mirrors are still pending.
 */
function mirrorGlobalField(origin: Entry, section: string, field: string, value: unknown): () => void {
  const key = `${section}\0${field}`;
  const global = isGlobal(section, field);
  const token = {};
  if (global) {
    for (const other of entries.values()) {
      if (other === origin) continue;
      other.gen++;
      // A newer global edit supersedes this profile's older intent for the field, even one still in flight.
      other.unconfirmed.delete(key);
      other.fieldGen.set(key, (other.fieldGen.get(key) ?? 0) + 1);
      other.mirrorGen.set(key, (other.mirrorGen.get(key) ?? 0) + 1);
      other.mirrors.set(key, { section, field, value, token });
      if (other.view.settings) publish(other, { settings: writeField(other.view.settings, section, field, value) });
    }
  }
  return () => {
    if (!global) return;
    for (const [profile, other] of entries) {
      if (other === origin) continue;
      if (other.mirrors.get(key)?.token === token) other.mirrors.delete(key);
      other.gen++;
      other.needsReconcile = true;
      if (other.loadSeq > 0 && other.pending === 0) void loadSettings(profile);
    }
  };
}

const REFRESH_ERROR = "Could not refresh settings, please reload";

const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);

/**
 * Settle unconfirmed edits against a fetch: the ones it shows are done, the rest stay on screen
 * and are resent. One that kept failing stays on screen too, unresolved: no fetch proves a late
 * commit is not still coming, so the saved value never replaces it behind the user's back.
 */
function settle(e: Entry, fetched: Settings): { settings: Settings; resend: Unconfirmed[]; unresolved: string[] } {
  let settings = fetched;
  const resend: Unconfirmed[] = [];
  const unresolved: string[] = [];
  for (const [key, u] of e.unconfirmed) {
    const saved = readField(fetched, u.section, u.field);
    const list = isMutedPlugins(u.section, u.field);
    const value = list ? withSwitches(saved, switched) : u.value;
    if (same(saved, value)) {
      e.unconfirmed.delete(key);
      if (list) switched.clear();
      u.onConfirmed?.();
      continue;
    }
    settings = writeField(settings, u.section, u.field, value);
    if (u.attempts >= MAX_ATTEMPTS) unresolved.push(`${u.section}.${u.field}`);
    else resend.push({ ...u, value });
  }
  e.needsReconcile = e.unconfirmed.size > 0;
  return { settings, resend, unresolved };
}

/**
 * Fetch the profile's settings. A response is dropped if a newer fetch started, and one that an
 * edit or settled save overtook is retried once the queue is idle, so the cache never stays on a
 * snapshot older than what it shows. Resolves once a fetch started after the call has landed, to
 * whether a response was applied.
 */
export function loadSettings(profile: string): Promise<boolean> {
  if (!profile) return Promise.resolve(false);
  const e = entry(profile);
  const { gen } = e;
  const seq = ++e.loadSeq;
  const request = fetchSettings(profile)
    .then((s): boolean | Promise<boolean> => {
      if (seq !== e.loadSeq) return e.loading;
      if (gen !== e.gen || e.pending > 0) {
        e.needsReconcile = true;
        if (e.pending === 0) return loadSettings(profile);
        return new Promise<void>((resolve) => e.afterDrain.push(resolve)).then(() => e.loading);
      }
      if (!s) {
        publish(e, { error: REFRESH_ERROR });
        return false;
      }
      const settled = settle(e, s);
      const { resend, unresolved } = settled;
      let settings = settled.settings;
      for (const m of e.mirrors.values()) settings = writeField(settings, m.section, m.field, m.value);
      const error =
        unresolved.length > 0
          ? `${CONFIRM_ERROR} ${unresolved.join(", ")}; showing your value. Reload to discard it`
          : e.view.error === REFRESH_ERROR || (e.unconfirmed.size === 0 && e.view.error?.startsWith(CONFIRM_ERROR))
            ? null
            : e.view.error;
      publish(e, { settings, error });
      for (const u of resend) void saveField(profile, u.section, u.field, u.value, u.send, u.attempts, u.onConfirmed);
      return true;
    })
    .catch(() => {
      if (seq === e.loadSeq && gen === e.gen && e.pending === 0) publish(e, { error: REFRESH_ERROR });
      return false;
    });
  e.loading = request;
  return request;
}

/**
 * Show `value` at once, then run `send` after the saves already queued for this profile.
 * Resolves to false only when the server rejected the write; an uncertain outcome keeps the
 * edit on screen and is settled by a fetch once the queue drains.
 */
export async function saveField(
  profile: string,
  section: string,
  field: string,
  value: unknown,
  send: Send,
  attempts = 0,
  onConfirmed?: () => void,
): Promise<boolean> {
  const e = entry(profile);
  const base = e.view.settings;
  const key = `${section}\0${field}`;
  const fieldGen = (e.fieldGen.get(key) ?? 0) + 1;
  e.fieldGen.set(key, fieldGen);
  e.unconfirmed.delete(key);
  e.mirrors.delete(key);
  e.gen++;
  e.pending++;
  publish(e, {
    // Another edit does not answer a "could not confirm" still waiting on the server.
    error: e.unconfirmed.size > 0 ? e.view.error : null,
    settings: base && writeField(base, section, field, value),
  });
  const list = isMutedPlugins(section, field);
  if (list) noteSwitches(base && readField(base, section, field), value);
  const switches = new Map(switched);
  const settleMirror = mirrorGlobalField(e, section, field, value);
  const mirrorGen = e.mirrorGen.get(key);
  // A newer global edit mirrored in while this send waited owns the field now.
  const superseded = () => e.mirrorGen.get(key) !== mirrorGen;
  const request = e.tail.then((): Promise<SaveOutcome> | SaveOutcome => {
    if (superseded()) return "committed";
    return list ? sendSwitches(profile, switches, send) : send(value);
  });
  e.tail = request.catch(() => undefined);
  const outcome = await request.catch((): SaveOutcome => "uncertain");
  e.gen++;
  e.pending--;
  if (outcome !== "committed") e.needsReconcile = true;
  // A resend that commits confirms the unconfirmed save that queued it.
  if (outcome === "committed" && attempts > 0) onConfirmed?.();
  settleMirror();
  // A newer edit of the same field supersedes this one, so only the latest keeps its intent.
  if (outcome === "uncertain" && e.fieldGen.get(key) === fieldGen) {
    e.unconfirmed.set(key, { section, field, value, send, attempts: attempts + 1, onConfirmed });
  }
  const error = outcome === "rejected" ? REJECTED_ERROR : outcome === "uncertain" ? UNCERTAIN_ERROR : e.view.error;
  publish(e, { error });
  if (e.pending === 0) {
    if (e.needsReconcile) void loadSettings(profile);
    for (const resolve of e.afterDrain.splice(0)) resolve();
  }
  return outcome !== "rejected";
}

/** Runs a save that writes by itself and resolves to its error, or null: "Saving…" while it is out, then what the
 *  Daemon has now and the error. */
export async function trackSave(profile: string, save: () => Promise<string | null>): Promise<void> {
  const e = entry(profile);
  e.gen++;
  e.pending++;
  publish(e, {});
  const error = await save().catch(() => UNCERTAIN_ERROR);
  const gen = ++e.gen;
  e.pending--;
  publish(e, { error: error ?? (e.unconfirmed.size > 0 ? e.view.error : null) });
  const loaded = loadSettings(profile);
  if (e.pending === 0) for (const resolve of e.afterDrain.splice(0)) resolve();
  await loaded;
  // The refresh can replace the error; once a newer save has started, that one's result counts.
  if (error && gen === e.gen) publish(e, { error });
}

export function resetSettingsStore(): void {
  entries.clear();
  switched.clear();
}
