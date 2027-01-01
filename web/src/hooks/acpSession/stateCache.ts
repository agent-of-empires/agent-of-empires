// Per-session ACP state: an in-memory LRU backed by versioned localStorage entries.

import { useCallback, useSyncExternalStore } from "react";
import { lastUserBoundaryIndex } from "../../lib/acpHistoryWindow";
import {
  BACKGROUND_TASK_STATUSES,
  emptyAcpState,
  landedNotSent,
  normaliseTurnState,
  withElicitationMode,
  revokeNativeAuthority,
  type AcpState,
  type ActivityRow,
  type BackgroundAgent,
  type BackgroundTask,
  type QueuedPrompt,
  type SubagentRecord,
  type LifecycleRun,
  type WorkflowRun,
} from "../../lib/acpTypes";
import {
  PENDING_DONE_KEY_PREFIX,
  PENDING_KEY_PREFIX,
  QUEUE_CLEAR_PAUSE_KEY_PREFIX,
  STORAGE_KEY_PREFIX,
  STATE_TTL_MS,
  UNSENT_KEY_PREFIX,
  type PersistedEntry,
} from "../../lib/acpStateStorage";
import { newRandomId } from "../../lib/randomId";
import { SCROLL_KEY_PREFIX } from "../../lib/acpScrollState";
import { safeGetItem, safeSetItem } from "../../lib/safeStorage";

const STATE_CACHE_CAP = 32;
const stateCache = new Map<string, AcpState>();
const stateListeners = new Map<string, Set<() => void>>();

export const NATIVE_INPUT_UNCONFIRMED = "The agent is not ready. Try again when it is ready.";

export interface LiveAcpActions {
  cancelPrompt: () => Promise<string | null>;
  cancelSubagent: (childId: string) => Promise<string | null>;
}

const liveActions = new Map<string, { owner: symbol; actions: LiveAcpActions }>();

/** Live callbacks have their own lifetime, never the cached state's lifetime. */
export function registerLiveAcpActions(sessionId: string, owner: symbol, actions: LiveAcpActions): () => void {
  const entry = { owner, actions };
  liveActions.set(sessionId, entry);
  return () => {
    if (liveActions.get(sessionId) === entry) liveActions.delete(sessionId);
  };
}

export function getLiveAcpActions(sessionId: string): LiveAcpActions | undefined {
  return liveActions.get(sessionId)?.actions;
}

export function ownsLiveAcpActions(sessionId: string, owner: symbol): boolean {
  return liveActions.get(sessionId)?.owner === owner;
}

function storageKey(sessionId: string): string {
  return STORAGE_KEY_PREFIX + sessionId;
}

/** A stored entry with a usable timestamp, or null when it is missing or corrupt. */
function parseEntry<T extends { savedAt: number } = PersistedEntry>(raw: string | null): T | null {
  if (raw === null) return null;
  try {
    const parsed = JSON.parse(raw) as T | null;
    return parsed && typeof parsed.savedAt === "number" && !Number.isNaN(parsed.savedAt) ? parsed : null;
  } catch {
    return null;
  }
}

function keysWithPrefix(prefix: string): string[] {
  const keys: string[] = [];
  for (let i = 0; i < window.localStorage.length; i++) {
    const k = window.localStorage.key(i);
    if (k?.startsWith(prefix)) keys.push(k);
  }
  return keys;
}

const persistedKeys = () => keysWithPrefix(STORAGE_KEY_PREFIX);

/** Whether a transcript has something that neither a replay nor an entry of its own can bring back. */
function holdsOnlyCopy(sessionId: string, { savedAt, state }: PersistedEntry): boolean {
  // Too old to load again; the next sweep removes it.
  if (Date.now() - savedAt > STATE_TTL_MS) return false;
  try {
    const { queuedPrompts, rejectedPrompts = [], dismissedLabels = [] } = state;
    const { sessionNotices = [], dismissedNoticeIds = [] } = state;
    return (
      // A replay reads only the latest events, which may no longer hold the rejection.
      rejectedPrompts.length > 0 ||
      // The Daemon still reports these, so without the state they show again.
      sessionNotices.some((n) => dismissedNoticeIds.includes(n.id)) ||
      queuedPrompts.some((q) => q.pending && !isDurable(sessionId, q)) ||
      // An older dashboard didn't renew these, so they can expire before the transcript.
      dismissedLabels.some((l) => (storedAt(labelledKey(sessionId, l)) ?? 0) < savedAt)
    );
  } catch {
    // Malformed, so it doesn't load either.
    return false;
  }
}

// Only ever touches `aoe:acp-state:v1:*`: drafts and other keys are authoritative and must survive.
export function evictOldestPersistedAcpState(currentKey: string): boolean {
  if (typeof window === "undefined") return false;
  try {
    let oldest: [key: string, raw: string] | null = null;
    let oldestTime = Infinity;
    let firstCorrupt: [key: string, raw: string] | null = null;
    for (const k of persistedKeys()) {
      if (k === currentKey) continue;
      const raw = window.localStorage.getItem(k);
      if (raw === null) continue;
      const parsed = parseEntry(raw);
      if (!parsed) firstCorrupt ??= [k, raw];
      else if (parsed.savedAt < oldestTime && !holdsOnlyCopy(k.slice(STORAGE_KEY_PREFIX.length), parsed)) {
        oldestTime = parsed.savedAt;
        oldest = [k, raw];
      }
    }
    const victim = firstCorrupt ?? oldest;
    if (!victim) return false;
    // Another tab can save it while the others are read, and then it may hold an only copy.
    const now = window.localStorage.getItem(victim[0]);
    if (now === null) return true;
    if (now !== victim[1]) return evictOldestPersistedAcpState(currentKey);
    window.localStorage.removeItem(victim[0]);
    return true;
  } catch {
    return false;
  }
}

/** Evicts saved transcripts, oldest first, until the write fits: the Daemon has those conversations. Gives up once
 *  `outdated`, since another tab can store something newer before each try. */
export function storeWithEviction(key: string, value: string, outdated = () => false): boolean {
  while (!safeSetItem(key, value)) {
    if (!evictOldestPersistedAcpState(key) || outdated()) return false;
  }
  return true;
}

// Optimistic rows and in-flight ids are ephemeral, and attachment bytes would blow the quota
// (text alone would drain a degraded prompt on reload), so none of them are persisted.
function toPersistedState(state: AcpState, durable: (row: QueuedPrompt) => boolean): AcpState {
  state = revokeNativeAuthority(state);
  const base: AcpState =
    state.optimisticRows.length > 0 ||
    state.inflightPromptIds.length > 0 ||
    state.restartInFlight ||
    state.restartFailure !== null ||
    state.interactionError ||
    state.unresolvedRemovals.length > 0 ||
    state.restartFailedStart ||
    state.retriedError !== null
      ? {
          ...state,
          optimisticRows: [],
          inflightPromptIds: [],
          restartInFlight: false,
          restartFailure: null,
          interactionError: null,
          unresolvedRemovals: [],
          restartFailedStart: false,
          retriedError: null,
        }
      : state;
  // A pending row leaves the transcript only once its own entry (or its terminal mark) is durable.
  const dropped = (q: QueuedPrompt) => !!q.attachments?.length || (q.pending === true && durable(q));
  if (!base.queuedPrompts.some(dropped)) return base;
  return { ...base, queuedPrompts: base.queuedPrompts.filter((q) => !dropped(q)) };
}

// An unconfirmed queued prompt is the only retry copy. Each lives in its own entry, written at once and never
// part of the throttled transcript, so a stale snapshot or a concurrent tab can neither erase nor resurrect it.
interface PendingEntry {
  savedAt: number;
  row: QueuedPrompt;
}

/** What `dropPendingRow` leaves: no row to send, but maybe the text of a refused one until its Not sent row is stored. */
interface DroppedEntry {
  savedAt: number;
  row?: undefined;
  unsent?: string;
}

const pendingPrefix = (sessionId: string) => `${PENDING_KEY_PREFIX}${sessionId}:`;
// Written when a tab confirms or removes a row, so a legacy transcript copy is never adopted again.
const donePrefix = (sessionId: string) => `${PENDING_DONE_KEY_PREFIX}${sessionId}:`;
const clearPausePrefix = (sessionId: string) => `${QUEUE_CLEAR_PAUSE_KEY_PREFIX}${sessionId}:`;

interface QueueClearPause {
  savedAt: number;
  ids: readonly string[];
}

const pageQueueClearPauses = new Map<string, Map<string, QueueClearPause>>();

function readQueueClearPause(key: string): QueueClearPause | null {
  const pause = parseEntry<QueueClearPause>(window.localStorage.getItem(key));
  return pause && Array.isArray(pause.ids) ? pause : null;
}

function queueClearPauses(sessionId: string): ReadonlyMap<string, QueueClearPause> | undefined {
  try {
    const pauses = new Map<string, QueueClearPause>();
    for (const key of keysWithPrefix(clearPausePrefix(sessionId))) {
      const pause = readQueueClearPause(key);
      if (pause) pauses.set(key, pause);
    }
    if (pauses.size) pageQueueClearPauses.set(sessionId, pauses);
    else pageQueueClearPauses.delete(sessionId);
  } catch {
    // Keep the last known scopes when storage becomes unreadable.
  }
  return pageQueueClearPauses.get(sessionId);
}

function removeQueueClearPauses(sessionId: string, keys: string[]): void {
  const pauses = pageQueueClearPauses.get(sessionId);
  for (const key of keys) pauses?.delete(key);
  if (pauses?.size === 0) pageQueueClearPauses.delete(sessionId);
  removePersisted(() => keys);
}

/** Keep each attempt's scope in one write, and give its owner a way to release it after a refusal. */
export function persistQueueClearPause(sessionId: string, ids: readonly string[]): (() => void) | null {
  const key = clearPausePrefix(sessionId) + newRandomId();
  const pause: QueueClearPause = { savedAt: Date.now(), ids: [...ids] };
  const body = JSON.stringify(pause);
  const saved =
    safeSetItem(key, body) || (evictOldestPersistedAcpState(storageKey(sessionId)) && safeSetItem(key, body));
  if (!saved) return null;

  const pauses = pageQueueClearPauses.get(sessionId) ?? new Map<string, QueueClearPause>();
  pauses.set(key, pause);
  pageQueueClearPauses.set(sessionId, pauses);
  return () => removeQueueClearPauses(sessionId, [key]);
}

/** Only other tabs receive storage events. A successful Clear writes done marks before releasing its pause. */
export function onQueueClearRelease(sessionId: string, release: (ids: readonly string[]) => void): () => void {
  const onStorage = (event: StorageEvent) => {
    if (event.newValue !== null || !event.key?.startsWith(clearPausePrefix(sessionId))) return;
    const pause = parseEntry<QueueClearPause>(event.oldValue);
    if (Array.isArray(pause?.ids)) release(pause.ids);
  };
  window.addEventListener("storage", onStorage);
  return () => window.removeEventListener("storage", onStorage);
}

const storedAt = (key: string) => parseEntry<{ savedAt: number }>(safeGetItem(key))?.savedAt;

function hasStored(key: string): boolean {
  try {
    return window.localStorage.getItem(key) !== null;
  } catch {
    return false;
  }
}

/** Removed or answered: its mark is stored, or its entry is empty because the mark had no room. */
function isFinished(sessionId: string, id: string): boolean {
  if (hasStored(donePrefix(sessionId) + id)) return true;
  const entry = parseEntry<PendingEntry | DroppedEntry>(safeGetItem(pendingPrefix(sessionId) + id));
  return entry !== null && !entry.row;
}

/** Whether a row's own entry or mark decides what a load shows. A load ignores an entry past its age, so that one counts
 *  only when it says something else than the row: an edit or a removal by another tab. */
function isDurable(sessionId: string, { id, text }: QueuedPrompt): boolean {
  if (isFinished(sessionId, id)) return true;
  const entry = parseEntry<PendingEntry>(safeGetItem(pendingPrefix(sessionId) + id));
  return entry !== null && (Date.now() - entry.savedAt <= STATE_TTL_MS || entry.row.text !== text);
}

function readPendingRows(sessionId: string): QueuedPrompt[] {
  const rows: QueuedPrompt[] = [];
  try {
    for (const k of keysWithPrefix(pendingPrefix(sessionId))) {
      const parsed = JSON.parse(window.localStorage.getItem(k) ?? "null") as PendingEntry | null;
      if (parsed?.row && Date.now() - parsed.savedAt <= STATE_TTL_MS) rows.push(parsed.row);
    }
  } catch {
    // Storage unavailable or corrupt.
  }
  return rows.sort((a, b) => a.queuedAt.localeCompare(b.queuedAt));
}

export function isQueuedReplayBlocked(sessionId: string, id: string): boolean {
  if (isFinished(sessionId, id)) return true;
  for (const pause of queueClearPauses(sessionId)?.values() ?? []) {
    if (pause.ids.includes(id)) return true;
  }
  return false;
}

// Project saved pauses onto the strip without copying them into the stored drafts.
export function withQueueClearPauses(sessionId: string, rows: QueuedPrompt[]): QueuedPrompt[] {
  if (!rows.some((q) => q.pending)) return rows;
  const pauses = queueClearPauses(sessionId);
  if (!pauses) return rows;
  const paused = new Set([...pauses.values()].flatMap((pause) => pause.ids));
  return rows.map((q) => (q.pending && paused.has(q.id) ? { ...q, clearPending: true } : q));
}

function retireQueueClearPauses(sessionId: string): void {
  const finished: string[] = [];
  for (const [key, pause] of queueClearPauses(sessionId) ?? []) {
    if (pause.ids.every((id) => hasStored(donePrefix(sessionId) + id))) finished.push(key);
  }
  removeQueueClearPauses(sessionId, finished);
}

// Rows with attachments are never persisted: their bytes would blow the quota.
function pendingRowsOf(state: AcpState): QueuedPrompt[] {
  return state.queuedPrompts.filter((q) => q.pending && !q.attachments?.length);
}

// Per session, the ids this tab saw pending at its last sync (so it removes only rows it removed itself) and
// the text it has durably written for each (so a failed write is retried and an edit is rewritten).
const knownPendingIds = new Map<string, ReadonlySet<string>>();
const writtenPendingText = new Map<string, Map<string, string>>();

function writePendingRow(sessionId: string, row: QueuedPrompt, outdated?: () => boolean): boolean {
  const key = pendingPrefix(sessionId) + row.id;
  const body = JSON.stringify({ savedAt: Date.now(), row } satisfies PendingEntry);
  // Also in place of this Session's own transcript: with an entry, no tab that evicts one can take the row along.
  const ok = storeWithEviction(key, body, outdated);
  if (ok) {
    const written = writtenPendingText.get(sessionId) ?? new Map<string, string>();
    written.set(row.id, row.text);
    writtenPendingText.set(sessionId, written);
  }
  return ok;
}

function writeDoneMark(sessionId: string, id: string): boolean {
  const key = donePrefix(sessionId) + id;
  const body = JSON.stringify({ savedAt: Date.now() });
  return safeSetItem(key, body) || (evictOldestPersistedAcpState(storageKey(sessionId)) && safeSetItem(key, body));
}

/** Empties the entry of a row that must not be sent again: dropped, or answered. That always fits and makes room for its
 *  terminal mark, so a reload can't send it either. A refused row's text, `unsent`, stays in it. */
export function dropPendingRow(sessionId: string, id: string, unsent?: string): void {
  const key = pendingPrefix(sessionId) + id;
  const entry = parseEntry<PendingEntry | DroppedEntry>(safeGetItem(key));
  // Already dropped: the text may be a refused row's of another tab.
  if (!hasStored(key) || (entry && !entry.row)) return;
  // An edit that was too long to store may not fit here either.
  if (!storeDropped(key, unsent) && unsent !== undefined) storeDropped(key, entry?.row?.text);
}

const storeDropped = (key: string, unsent?: string) =>
  safeSetItem(key, JSON.stringify({ savedAt: Date.now(), unsent } satisfies DroppedEntry));

const unsentText = (sessionId: string, id: string) =>
  parseEntry<DroppedEntry>(safeGetItem(pendingPrefix(sessionId) + id))?.unsent;

/** Once a refused row's Not sent row is stored, dismissed or put back, its first entry gives the text up. */
export function releaseUnsentText(sessionId: string, id: string): void {
  if (unsentText(sessionId, id) !== undefined) storeDropped(pendingPrefix(sessionId) + id);
}

function syncPendingRows(sessionId: string, state: AcpState): void {
  if (typeof window === "undefined") return;
  const rows = pendingRowsOf(state);
  const ids = new Set(rows.map((q) => q.id));
  const written = writtenPendingText.get(sessionId);
  const before = knownPendingIds.get(sessionId);
  const known = new Set(ids);
  let retired = false;
  try {
    for (const id of before ?? []) {
      if (ids.has(id)) continue;
      // The Daemon's own row shows the refusal, so this browser keeps none.
      const landed = state.activity.some((r) => r.id === id) && !state.optimisticRows.some((r) => r.id === id);
      if (landed) releaseUnsentText(sessionId, id);
      // The terminal mark goes first; until it is stored the row stays tracked and its entry stays, so this retries.
      if (unsentText(sessionId, id) !== undefined || !writeDoneMark(sessionId, id)) {
        known.add(id);
        continue;
      }
      retired = true;
      window.localStorage.removeItem(pendingPrefix(sessionId) + id);
      written?.delete(id);
    }
    for (const row of rows) {
      const stored = written?.get(row.id);
      if (stored === row.text) continue;
      if (stored === undefined && !before?.has(row.id)) {
        // A row sent and then queued again under its id is unfinished again.
        window.localStorage.removeItem(donePrefix(sessionId) + row.id);
        writePendingRow(sessionId, row);
        continue;
      }
      // An edit, or a write that had no room, must not recreate a row another tab already confirmed or removed.
      const settled = () =>
        isFinished(sessionId, row.id) || (stored !== undefined && !hasStored(pendingPrefix(sessionId) + row.id));
      if (!settled()) writePendingRow(sessionId, row, settled);
    }
  } catch {
    // Storage unavailable.
  }
  knownPendingIds.set(sessionId, known);
  if (retired) retireQueueClearPauses(sessionId);
}

/** The state with its unconfirmed rows taken from their own entries; the stored list never carries pending rows. */
function withStoredPendingRows(sessionId: string, state: AcpState): AcpState {
  const stored = new Map(readPendingRows(sessionId).map((q) => [q.id, q]));
  if (stored.size === 0) return state;
  const queued = state.queuedPrompts.map((q) => (q.pending && stored.has(q.id) ? stored.get(q.id)! : q));
  const known = new Set(queued.map((q) => q.id));
  return { ...state, queuedPrompts: [...queued, ...[...stored.values()].filter((q) => !known.has(q.id))] };
}

// Rows an older bundle left only in the transcript get their own entry; one another tab already finished is dropped.
function adoptPendingRows(sessionId: string, state: AcpState): AcpState {
  const finished = (q: QueuedPrompt) => q.pending === true && isFinished(sessionId, q.id);
  const live = state.queuedPrompts.some(finished)
    ? { ...state, queuedPrompts: state.queuedPrompts.filter((q) => !finished(q)) }
    : state;
  if (knownPendingIds.has(sessionId)) return live;
  const rows = pendingRowsOf(live);
  knownPendingIds.set(sessionId, new Set(rows.map((q) => q.id)));
  const stored = new Set(readPendingRows(sessionId).map((q) => q.id));
  const written = new Map<string, string>();
  writtenPendingText.set(sessionId, written);
  for (const row of rows) {
    if (stored.has(row.id)) written.set(row.id, row.text);
    else writePendingRow(sessionId, row, () => isFinished(sessionId, row.id));
  }
  return live;
}

// A Not sent or Not confirmed row (for a Not sent one, the only copy of its text) has its own entry like an unconfirmed
// queued prompt, so a reload keeps it. Its attachments keep only their count: their bytes would blow the quota.
interface LabelledEntry {
  savedAt: number;
  row: ActivityRow;
}

// A dismissed server label has its entry under its `handoffKey` with them, so it is cleared with them.
const labelledPrefix = (sessionId: string) => `${UNSENT_KEY_PREFIX}${sessionId}:`;
// An API prompt id may hold a colon, which would read as part of the Session id.
const labelledKey = (sessionId: string, id: string) => labelledPrefix(sessionId) + encodeURIComponent(id);
// Not those of a Session whose id continues this one after a colon.
const labelledKeys = (sessionId: string) =>
  keysWithPrefix(labelledPrefix(sessionId)).filter((k) => !k.slice(labelledPrefix(sessionId).length).includes(":"));
const isDismissal = (key: string) =>
  parseEntry<{ savedAt: number; dismissed?: true }>(window.localStorage.getItem(key))?.dismissed === true;
const LABELLED_ROWS_CAP = 20;
// Per session, the label and attempt this tab has stored for each row, so it removes only entries it wrote or read.
const storedLabels = new Map<string, Map<string, string>>();

const labelOf = (row: ActivityRow) => (row.notSent ? "notSent" : row.unconfirmed ? "unconfirmed" : null);
const storedLabelOf = (row: ActivityRow) => `${labelOf(row)}@${row.promptSeq ?? ""}`;

function storedLabelledRow({ attachments, unconfirmedMessage: _message, ...row }: ActivityRow): ActivityRow {
  const notKept = (attachments?.length ?? 0) + (row.attachmentsNotKept ?? 0);
  return notKept > 0 ? { ...row, attachmentsNotKept: notKept } : row;
}

function readLabelledRows(sessionId: string): ActivityRow[] {
  const rows: ActivityRow[] = [];
  try {
    for (const k of labelledKeys(sessionId)) {
      const parsed = parseEntry<LabelledEntry>(window.localStorage.getItem(k));
      if (parsed?.row && labelOf(parsed.row) && Date.now() - parsed.savedAt <= STATE_TTL_MS) rows.push(parsed.row);
    }
  } catch {
    // Storage unavailable or corrupt.
  }
  return rows.sort((a, b) => a.at.localeCompare(b.at));
}

/** Refused rows whose text is only in their first entry: the page closed, or storage had no room for more. */
function readUnsentRows(sessionId: string): ActivityRow[] {
  const rows: ActivityRow[] = [];
  for (const k of keysWithPrefix(pendingPrefix(sessionId))) {
    const id = k.slice(pendingPrefix(sessionId).length);
    const entry = parseEntry<DroppedEntry>(window.localStorage.getItem(k));
    // With a colon, it is a row of a Session whose id continues this one.
    if (id.includes(":") || entry?.unsent === undefined || Date.now() - entry.savedAt > STATE_TTL_MS) continue;
    rows.push({
      id,
      kind: "user_prompt",
      text: entry.unsent,
      at: new Date(entry.savedAt).toISOString(),
      notSent: true,
    });
  }
  return rows;
}

// A row whose entry went past the cap: it stays on screen, unstored, and isn't written again.
const CAPPED = "capped";
// A row whose entry had no room yet, while `readUnsentRows` finds its text.
const UNSTORED = "unstored";

/** Keeps the newest rows' entries; the oldest go past the cap. */
function capLabelledRows(sessionId: string, labels: Map<string, string>): void {
  const rows = readLabelledRows(sessionId);
  for (const row of rows.slice(0, Math.max(0, rows.length - LABELLED_ROWS_CAP))) {
    window.localStorage.removeItem(labelledKey(sessionId, row.id));
    if (labels.has(row.id)) labels.set(row.id, CAPPED);
  }
}

function syncLabelledRows(sessionId: string, state: AcpState): void {
  if (typeof window === "undefined") return;
  const stored = storedLabels.get(sessionId);
  const rows = state.optimisticRows.filter((r) => labelOf(r) !== null);
  if (rows.length === 0 && !stored?.size) return;
  const labels = new Map<string, string>();
  try {
    const live = new Set(rows.map((r) => r.id));
    // Dismissed, or replaced by its server row. Tracked until its entry is gone, so a failed removal is retried.
    for (const [id, label] of stored ?? []) {
      if (live.has(id)) continue;
      try {
        window.localStorage.removeItem(labelledKey(sessionId, id));
        releaseUnsentText(sessionId, id);
      } catch {
        labels.set(id, label);
      }
    }
    let wrote = false;
    for (const row of rows) {
      const label = storedLabelOf(row);
      const before = stored?.get(row.id);
      if (before === CAPPED) {
        labels.set(row.id, CAPPED);
        continue;
      }
      if (before !== label) {
        const key = labelledKey(sessionId, row.id);
        // Learning a label's attempt neither restarts its retention nor brings back an entry removed elsewhere.
        const learned = before?.startsWith(`${labelOf(row)}@`);
        const old = learned ? parseEntry<LabelledEntry>(window.localStorage.getItem(key)) : null;
        // Another tab removed the entry, or stored, dismissed or put back the row whose text was kept.
        const kept = before === UNSTORED || unsentText(sessionId, row.id) !== undefined;
        const settled = () => (learned && !hasStored(key)) || (kept && unsentText(sessionId, row.id) === undefined);
        if ((learned && !old) || settled()) {
          labels.set(row.id, label);
          continue;
        }
        const savedAt = old?.savedAt ?? Date.now();
        const body = JSON.stringify({ savedAt, row: storedLabelledRow(row) } satisfies LabelledEntry);
        // Not tracked as stored when the write fails, so the next sync retries it.
        if (!storeWithEviction(key, body, settled)) {
          if (settled()) labels.set(row.id, label);
          else if (before) labels.set(row.id, before);
          else if (kept) labels.set(row.id, UNSTORED);
          continue;
        }
        releaseUnsentText(sessionId, row.id);
        wrote = true;
      }
      labels.set(row.id, label);
    }
    if (wrote) capLabelledRows(sessionId, labels);
  } catch {
    // Storage unavailable.
  }
  storedLabels.set(sessionId, labels);
}

const storedDismissals = new Map<string, readonly string[]>();

const storeDismissal = (key: string) => safeSetItem(key, JSON.stringify({ savedAt: Date.now(), dismissed: true }));

function syncDismissedLabels(sessionId: string, labels: readonly string[]): void {
  const before = storedDismissals.get(sessionId) ?? [];
  if (labels === before) return;
  // Left untracked when the write fails, so the next sync retries it.
  const stored = labels.filter((l) => before.includes(l) || storeDismissal(labelledKey(sessionId, l)));
  storedDismissals.set(sessionId, stored.length === labels.length ? labels : stored);
}

/** Reading renews the entries, so they expire only with a Session nobody opens. */
function readDismissedLabels(sessionId: string): string[] {
  const keys = labelledKeys(sessionId).filter(isDismissal);
  keys.forEach(storeDismissal);
  const labels = keys.map((k) => decodeURIComponent(k.slice(labelledPrefix(sessionId).length)));
  storedDismissals.set(sessionId, labels);
  return labels;
}

/** The Sessions with Structured view state stored in this browser. */
export function storedAcpSessionIds(): string[] {
  const ids: string[] = [];
  try {
    for (const prefix of [STORAGE_KEY_PREFIX, SCROLL_KEY_PREFIX])
      for (const key of keysWithPrefix(prefix)) ids.push(key.slice(prefix.length));
    for (const prefix of [PENDING_KEY_PREFIX, PENDING_DONE_KEY_PREFIX, UNSENT_KEY_PREFIX, QUEUE_CLEAR_PAUSE_KEY_PREFIX])
      // Row ids hold no colon; a Session id may.
      for (const key of keysWithPrefix(prefix)) ids.push(key.slice(prefix.length, key.lastIndexOf(":")));
  } catch {
    // Storage unavailable.
  }
  return ids;
}

/** Removes the stored state, scroll position, queued prompts, delivery marks, labelled rows and Clear pauses of
 *  Sessions not in `sessionIds`, such as one deleted from another browser or the CLI. A Session this page holds in
 *  memory is left alone: it may be newer than the list of ids. */
export function sweepOrphanAcpState(sessionIds: ReadonlySet<string>): void {
  for (const sessionId of new Set(storedAcpSessionIds()))
    if (!sessionIds.has(sessionId) && !stateCache.has(sessionId) && !pendingPersist.has(sessionId))
      clearAcpCache(sessionId);
}

/** The state with its stored labelled rows back in the transcript, dropping any whose server row replaces it. */
function withStoredLabelledRows(sessionId: string, state: AcpState): AcpState {
  const stored = readLabelledRows(sessionId);
  const unstored = readUnsentRows(sessionId).filter((u) => !stored.some((r) => r.id === u.id));
  const rows = stored.concat(unstored).sort((a, b) => a.at.localeCompare(b.at));
  const labels = new Map<string, string>();
  storedLabels.set(sessionId, labels);
  if (rows.length === 0) return state;
  const landed = new Set(
    state.activity.flatMap((r) => (r.kind === "user_prompt" ? [r.id, ...(r.mergedPromptIds ?? [])] : [])),
  );
  const shown = new Set(state.optimisticRows.map((r) => r.id));
  const back: ActivityRow[] = [];
  for (const row of rows) {
    const server = state.activity.find((r) => r.id === row.id);
    const held = server ? landedNotSent(row, server, state.lastSeq) : landed.has(row.id) ? null : row;
    if (!held) {
      window.localStorage.removeItem(labelledKey(sessionId, row.id));
      releaseUnsentText(sessionId, row.id);
      continue;
    }
    labels.set(row.id, unstored.includes(row) ? UNSTORED : storedLabelOf(row));
    if (!shown.has(row.id)) back.push(held);
  }
  return back.length > 0 ? { ...state, optimisticRows: state.optimisticRows.concat(back) } : state;
}

export function persistState(sessionId: string, state: AcpState, savedAt = Date.now()): void {
  const key = storageKey(sessionId);
  const persisted = toPersistedState(state, (row) => isDurable(sessionId, row));
  const body = JSON.stringify({ savedAt, state: persisted } satisfies PersistedEntry);
  // As reading does, so that a dismissal outlasts this transcript even when that is evicted.
  for (const label of state.dismissedLabels) storeDismissal(labelledKey(sessionId, label));
  // On a quota failure evict one entry and retry once; the cache is best effort.
  if (!safeSetItem(key, body) && evictOldestPersistedAcpState(key)) safeSetItem(key, body);
}

// Rows with no user prompt and older history pending would open mid-turn. Drop the rows and cursor so replay
// reloads the transcript from the tail; folded control state keeps its own cursor and is untouched.
function reopenState(state: AcpState): AcpState {
  state = revokeNativeAuthority(state);
  if (state.oldestSeq > 1 && lastUserBoundaryIndex(state.activity) < 0) return { ...state, activity: [], oldestSeq: 0 };
  return state;
}

function isTaskRecord(t: unknown): boolean {
  if (typeof t !== "object" || t === null) return false;
  const { taskId, status } = t as Partial<BackgroundTask>;
  return typeof taskId === "string" && BACKGROUND_TASK_STATUSES.some((s) => s === status);
}

export function loadPersistedState(sessionId: string): AcpState | undefined {
  if (typeof window === "undefined") return undefined;
  try {
    const parsed = parseEntry(window.localStorage.getItem(storageKey(sessionId)));
    let base: AcpState | undefined;
    if (parsed && typeof parsed.state === "object" && parsed.state !== null) {
      const state = parsed.state as Partial<AcpState>;
      if (
        Date.now() - parsed.savedAt > STATE_TTL_MS ||
        typeof state.lastSeq !== "number" ||
        !Array.isArray(state.activity) ||
        !Array.isArray(state.queuedPrompts)
      ) {
        window.localStorage.removeItem(storageKey(sessionId));
      } else {
        // Merge over defaults so entries from an older bundle gain newly added fields.
        base = { ...emptyAcpState(), ...(state as AcpState) };
        // An older bundle stored task ids rather than records; the daemon's snapshot refills them.
        if (!Array.isArray(base.backgroundTasks) || !base.backgroundTasks.every(isTaskRecord))
          base.backgroundTasks = [];
        base.pendingElicitations = base.pendingElicitations.map(withElicitationMode);
      }
    }
    // Unconfirmed rows and dismissed labels outlive a missing or evicted transcript.
    // The transcript's own list covers a marker that expired while the Session stayed open.
    const dismissedLabels = [...new Set([...(base?.dismissedLabels ?? []), ...readDismissedLabels(sessionId)])];
    const loaded = withStoredLabelledRows(
      sessionId,
      adoptPendingRows(sessionId, withStoredPendingRows(sessionId, { ...(base ?? emptyAcpState()), dismissedLabels })),
    );
    const kept = loaded.queuedPrompts.length + loaded.optimisticRows.length + dismissedLabels.length;
    if (!base && kept === 0) return undefined;
    return reopenState(normaliseTurnState(loaded));
  } catch {
    return undefined;
  }
}

function removePersisted(keys: () => string[]): void {
  if (typeof window === "undefined") return;
  try {
    for (const k of keys()) window.localStorage.removeItem(k);
  } catch {
    // Storage unavailable.
  }
}

let sweptStorage = false;
export function sweepExpiredStorage(): void {
  if (sweptStorage) return;
  sweptStorage = true;
  const now = Date.now();
  for (const keys of [
    persistedKeys,
    () => keysWithPrefix(PENDING_KEY_PREFIX),
    () => keysWithPrefix(PENDING_DONE_KEY_PREFIX),
    () => keysWithPrefix(UNSENT_KEY_PREFIX),
  ]) {
    removePersisted(() =>
      keys().filter((k) => {
        const parsed = parseEntry(window.localStorage.getItem(k));
        return !parsed || now - parsed.savedAt > STATE_TTL_MS;
      }),
    );
  }
  removePersisted(() =>
    keysWithPrefix(QUEUE_CLEAR_PAUSE_KEY_PREFIX).filter((key) => {
      const pause = readQueueClearPause(key);
      if (!pause) return true;
      if (now - pause.savedAt <= STATE_TTL_MS) return false;
      const sessionId = key.slice(QUEUE_CLEAR_PAUSE_KEY_PREFIX.length, key.lastIndexOf(":"));
      const cachedRows = parseEntry(window.localStorage.getItem(storageKey(sessionId)))?.state?.queuedPrompts;
      // A draft edit can outlive the original pause, including when the transcript holds the only copy.
      return pause.ids.every(
        (id) =>
          !hasStored(pendingPrefix(sessionId) + id) &&
          !(Array.isArray(cachedRows) && cachedRows.some((row) => row?.pending && row.id === id)),
      );
    }),
  );
}

function lruInsert(sessionId: string, value: AcpState): void {
  stateCache.delete(sessionId);
  stateCache.set(sessionId, value);
  while (stateCache.size > STATE_CACHE_CAP) {
    const oldest = stateCache.keys().next().value;
    if (oldest === undefined) break;
    stateCache.delete(oldest);
  }
}

export function cacheGet(sessionId: string): AcpState | undefined {
  const memory = stateCache.get(sessionId);
  // An evicted session can still have unflushed state, newer than anything in storage.
  const known = memory ?? pendingPersist.get(sessionId)?.state;
  const value = known ? reopenState(known) : loadPersistedState(sessionId);
  if (value === undefined) return undefined;
  lruInsert(sessionId, value);
  // Wake subscribers that rendered before the cache was primed or saw a pre-reset entry; deferred so it never fires mid-render.
  if (value !== memory) queueMicrotask(() => notifyStateListeners(sessionId));
  return value;
}

const PERSIST_THROTTLE_MS = 2000;
// `at` is when the snapshot was last captured, to detect another tab writing after it.
const pendingPersist = new Map<string, { state: AcpState; at: number; timer: ReturnType<typeof setTimeout> }>();

function schedulePersist(sessionId: string, state: AcpState): void {
  const pending = pendingPersist.get(sessionId);
  if (pending) {
    pending.state = state;
    pending.at = Date.now();
    return;
  }
  const timer = setTimeout(() => flushPersist(sessionId), PERSIST_THROTTLE_MS);
  pendingPersist.set(sessionId, { state, at: Date.now(), timer });
}

function storedSavedAt(sessionId: string): number {
  try {
    return parseEntry(window.localStorage.getItem(storageKey(sessionId)))?.savedAt ?? -Infinity;
  } catch {
    return -Infinity;
  }
}

/** Persist pending state now, for one session or all. */
export function flushPersist(sessionId?: string): void {
  for (const id of sessionId === undefined ? [...pendingPersist.keys()] : [sessionId]) {
    const pending = pendingPersist.get(id);
    if (!pending) continue;
    clearTimeout(pending.timer);
    pendingPersist.delete(id);
    // Entries carry capture time, so the newer capture wins whichever tab flushes first.
    if (storedSavedAt(id) > pending.at) continue;
    persistState(id, pending.state, pending.at);
  }
}

// localStorage only needs the latest state by the time the page is hidden or unloaded.
if (typeof window !== "undefined" && typeof document !== "undefined") {
  window.addEventListener("pagehide", () => flushPersist());
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "hidden") flushPersist();
  });
}

export function cacheSet(sessionId: string, value: AcpState): void {
  lruInsert(sessionId, value);
  syncPendingRows(sessionId, value);
  syncLabelledRows(sessionId, value);
  syncDismissedLabels(sessionId, value.dismissedLabels);
  schedulePersist(sessionId, value);
  notifyStateListeners(sessionId);
}

function notifyStateListeners(sessionId: string): void {
  for (const cb of stateListeners.get(sessionId) ?? []) cb();
}

function subscribeAcpState(sessionId: string, cb: () => void): () => void {
  let set = stateListeners.get(sessionId);
  if (!set) {
    set = new Set();
    stateListeners.set(sessionId, set);
  }
  set.add(cb);
  return () => {
    const s = stateListeners.get(sessionId);
    if (!s) return;
    s.delete(cb);
    if (s.size === 0) stateListeners.delete(sessionId);
  };
}

const EMPTY_ACTIVITY: ActivityRow[] = [];
const EMPTY_BACKGROUND_AGENTS: BackgroundAgent[] = [];
const EMPTY_BACKGROUND_TASKS: BackgroundTask[] = [];
const EMPTY_SUBAGENTS: SubagentRecord[] = [];
const EMPTY_WORKFLOW_RUNS: Record<string, WorkflowRun> = {};
const EMPTY_LIFECYCLE_RUNS: LifecycleRun[] = [];

/** One field of a session's cached state, so sibling panels need no second WebSocket. */
function useCachedField<T>(sessionId: string | null, pick: (state: AcpState) => T, empty: T): T {
  const subscribe = useCallback(
    (cb: () => void) => (sessionId ? subscribeAcpState(sessionId, cb) : () => {}),
    [sessionId],
  );
  const getSnapshot = useCallback(() => {
    const state = sessionId ? stateCache.get(sessionId) : undefined;
    return state ? pick(state) : empty;
  }, [sessionId, pick, empty]);
  return useSyncExternalStore(subscribe, getSnapshot);
}

const pickActivity = (s: AcpState) => s.activity;
const pickBackgroundAgents = (s: AcpState) => s.backgroundAgents;
const pickSubagents = (s: AcpState) => s.subagents;
const pickBackgroundTasks = (s: AcpState) => s.backgroundTasks;
const pickWorkflowRuns = (s: AcpState) => s.workflowRuns;
const pickLifecycleRuns = (s: AcpState) => s.lifecycleRuns;

export function useActivity(sessionId: string | null): ActivityRow[] {
  return useCachedField(sessionId, pickActivity, EMPTY_ACTIVITY);
}

export function useBackgroundAgents(sessionId: string | null): BackgroundAgent[] {
  return useCachedField(sessionId, pickBackgroundAgents, EMPTY_BACKGROUND_AGENTS);
}

export function useSubagents(sessionId: string | null): SubagentRecord[] {
  return useCachedField(sessionId, pickSubagents, EMPTY_SUBAGENTS);
}

export function useBackgroundTasks(sessionId: string | null): BackgroundTask[] {
  return useCachedField(sessionId, pickBackgroundTasks, EMPTY_BACKGROUND_TASKS);
}

export function useWorkflowRuns(sessionId: string | null): Record<string, WorkflowRun> {
  return useCachedField(sessionId, pickWorkflowRuns, EMPTY_WORKFLOW_RUNS);
}

export function useLifecycleRuns(sessionId: string | null): LifecycleRun[] {
  return useCachedField(sessionId, pickLifecycleRuns, EMPTY_LIFECYCLE_RUNS);
}

/** Drop one session's cached state, or all of it, so a reused id never shows a prior transcript. */
export function clearAcpCache(sessionId?: string): void {
  for (const id of sessionId === undefined ? [...pendingPersist.keys()] : [sessionId]) {
    const pending = pendingPersist.get(id);
    if (pending) clearTimeout(pending.timer);
    pendingPersist.delete(id);
  }
  if (sessionId === undefined) {
    stateCache.clear();
    knownPendingIds.clear();
    writtenPendingText.clear();
    storedLabels.clear();
    storedDismissals.clear();
    pageQueueClearPauses.clear();
    removePersisted(persistedKeys);
    removePersisted(() => keysWithPrefix(PENDING_KEY_PREFIX));
    removePersisted(() => keysWithPrefix(PENDING_DONE_KEY_PREFIX));
    removePersisted(() => keysWithPrefix(UNSENT_KEY_PREFIX));
    removePersisted(() => keysWithPrefix(QUEUE_CLEAR_PAUSE_KEY_PREFIX));
    removePersisted(() => keysWithPrefix(SCROLL_KEY_PREFIX));
  } else {
    stateCache.delete(sessionId);
    knownPendingIds.delete(sessionId);
    writtenPendingText.delete(sessionId);
    storedLabels.delete(sessionId);
    storedDismissals.delete(sessionId);
    pageQueueClearPauses.delete(sessionId);
    removePersisted(() => [
      storageKey(sessionId),
      ...keysWithPrefix(pendingPrefix(sessionId)),
      ...labelledKeys(sessionId),
      ...keysWithPrefix(donePrefix(sessionId)),
      ...keysWithPrefix(clearPausePrefix(sessionId)),
      SCROLL_KEY_PREFIX + sessionId,
    ]);
  }
}
