// Per-session ACP state: an in-memory LRU backed by versioned localStorage entries.

import { useCallback, useSyncExternalStore } from "react";
import { lastUserBoundaryIndex } from "../../lib/acpHistoryWindow";
import {
  BACKGROUND_TASK_STATUSES,
  emptyAcpState,
  landedNotSent,
  normaliseTurnState,
  withElicitationMode,
  type AcpState,
  type ActivityRow,
  type BackgroundAgent,
  type BackgroundTask,
  type QueuedPrompt,
  type RejectedPrompt,
  type SubagentRecord,
  type LifecycleRun,
  type WorkflowRun,
} from "../../lib/acpTypes";
import {
  PENDING_DONE_KEY_PREFIX,
  PENDING_KEY_PREFIX,
  QUEUE_CLEAR_PAUSE_KEY_PREFIX,
  REJECTED_KEY_PREFIX,
  STORAGE_KEY_PREFIX,
  STATE_TTL_MS,
  UNSENT_KEY_PREFIX,
  type PersistedEntry,
} from "../../lib/acpStateStorage";
import { newRandomId } from "../../lib/randomId";
import { SCROLL_KEY_PREFIX } from "../../lib/acpScrollState";
import { safeSetItem } from "../../lib/safeStorage";

const STATE_CACHE_CAP = 32;
const stateCache = new Map<string, AcpState>();
const stateListeners = new Map<string, Set<() => void>>();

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

function readTranscript(sessionId: string): PersistedEntry | null {
  try {
    return parseEntry(window.localStorage.getItem(storageKey(sessionId)));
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

/** Not those of a Session whose id continues this one after a colon. */
const keysOf = (prefix: string) => keysWithPrefix(prefix).filter((k) => !k.slice(prefix.length).includes(":"));

const persistedKeys = () => keysWithPrefix(STORAGE_KEY_PREFIX);

/** Whether a transcript has something that neither a replay nor an entry of its own can bring back. */
function holdsOnlyCopy(sessionId: string, { savedAt, state, rejected = [] }: PersistedEntry): boolean {
  // Too old to load again; the next sweep removes it.
  if (Date.now() - savedAt > STATE_TTL_MS) return false;
  try {
    const { queuedPrompts, rejectedPrompts = [], dismissedLabels = [] } = state;
    // An entry lasts twice as long as a transcript, so one that is no older than that covers all of its time.
    const covers = (id: string, missing: number) =>
      Date.now() - (storedAt(rejectedPrefix(sessionId) + id) ?? missing) <= STATE_TTL_MS;
    return (
      queuedPrompts.some((q) => q.pending && !isDurable(sessionId, q.id)) ||
      rejectedPrompts.some((p) => !covers(p.id, -Infinity)) ||
      // Listed without an entry: another tab removed it.
      rejected.some((id) => !covers(id, Infinity)) ||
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
    let oldestKey: string | null = null;
    let oldestTime = Infinity;
    let firstCorruptKey: string | null = null;
    for (const k of persistedKeys()) {
      if (k === currentKey) continue;
      const raw = window.localStorage.getItem(k);
      if (raw === null) continue;
      const parsed = parseEntry(raw);
      if (!parsed) firstCorruptKey ??= k;
      else if (parsed.savedAt < oldestTime && !holdsOnlyCopy(k.slice(STORAGE_KEY_PREFIX.length), parsed)) {
        oldestTime = parsed.savedAt;
        oldestKey = k;
      }
    }
    const victim = firstCorruptKey ?? oldestKey;
    if (!victim) return false;
    window.localStorage.removeItem(victim);
    return true;
  } catch {
    return false;
  }
}

/** Evicts saved transcripts, oldest first, until the write fits: the Daemon has those conversations. */
export function storeWithEviction(key: string, value: string): boolean {
  while (!safeSetItem(key, value)) {
    if (!evictOldestPersistedAcpState(key)) return false;
  }
  return true;
}

// Optimistic rows and in-flight ids are ephemeral, and attachment bytes would blow the quota
// (text alone would drain a degraded prompt on reload), so none of them are persisted.
function toPersistedState(state: AcpState, durable: (id: string) => boolean): AcpState {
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
  const dropped = (q: QueuedPrompt) => !!q.attachments?.length || (q.pending === true && durable(q.id));
  if (!base.queuedPrompts.some(dropped)) return base;
  return { ...base, queuedPrompts: base.queuedPrompts.filter((q) => !dropped(q)) };
}

// An unconfirmed queued prompt is the only retry copy. Each lives in its own entry, written at once and never
// part of the throttled transcript, so a stale snapshot or a concurrent tab can neither erase nor resurrect it.
interface PendingEntry {
  savedAt: number;
  row: QueuedPrompt;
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

const storedAt = (key: string) => parseEntry<{ savedAt: number }>(window.localStorage.getItem(key))?.savedAt;

function hasStored(key: string): boolean {
  try {
    return window.localStorage.getItem(key) !== null;
  } catch {
    return false;
  }
}

const isDurable = (sessionId: string, id: string) =>
  hasStored(pendingPrefix(sessionId) + id) || hasStored(donePrefix(sessionId) + id);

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
  if (hasStored(donePrefix(sessionId) + id)) return true;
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

function writePendingRow(sessionId: string, row: QueuedPrompt): boolean {
  const key = pendingPrefix(sessionId) + row.id;
  const body = JSON.stringify({ savedAt: Date.now(), row } satisfies PendingEntry);
  // A new row also takes the place of this Session's own transcript: with an entry, no tab that evicts one can take the
  // row along. An edit doesn't, because the mark of its removal could then find no room.
  const own = row.pendingEdit || hasStored(key) ? storageKey(sessionId) : key;
  const ok = safeSetItem(key, body) || (evictOldestPersistedAcpState(own) && safeSetItem(key, body));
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

function syncPendingRows(sessionId: string, state: AcpState): void {
  if (typeof window === "undefined") return;
  const rows = pendingRowsOf(state);
  const ids = new Set(rows.map((q) => q.id));
  const written = writtenPendingText.get(sessionId);
  const known = new Set(ids);
  let retired = false;
  try {
    for (const id of knownPendingIds.get(sessionId) ?? []) {
      if (ids.has(id)) continue;
      // The terminal mark goes first; until it is stored the row stays tracked and its entry stays, so this retries.
      if (!writeDoneMark(sessionId, id)) {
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
      // An edit must not recreate a row another tab already confirmed or removed.
      if (stored !== undefined && window.localStorage.getItem(pendingPrefix(sessionId) + row.id) === null) continue;
      // A row sent and then queued again under its id is unfinished again.
      if (stored === undefined) window.localStorage.removeItem(donePrefix(sessionId) + row.id);
      writePendingRow(sessionId, row);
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
  const finished = (q: QueuedPrompt) => q.pending === true && hasStored(donePrefix(sessionId) + q.id);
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
    else writePendingRow(sessionId, row);
  }
  return live;
}

// A replay reads only the latest events, so a rejected prompt has its own entry too, and leaves the transcript once that
// is stored. A tab removes the ones it has shown: one on Dismiss, all of them on the next turn.
interface RejectedEntry {
  savedAt: number;
  prompt: RejectedPrompt;
}

const rejectedPrefix = (sessionId: string) => `${REJECTED_KEY_PREFIX}${sessionId}:`;
/** Whether a transcript got past this rejected prompt and no longer shows it. */
const isSettled = (id: string, { state, rejected = [] }: PersistedEntry) =>
  Number(id.slice("rejected-".length)) <= state.lastSeq &&
  ![...rejected, ...(state.rejectedPrompts ?? []).map((p) => p.id)].includes(id);
// Per session, the ids this tab has stored or read, so it removes only those, and doesn't write one again that another
// tab removed.
const storedRejected = new Map<string, ReadonlySet<string>>();

/** Removes the entries that a slower tab stored again. */
function dropSettled(sessionId: string, transcript: PersistedEntry): void {
  const prefix = rejectedPrefix(sessionId);
  removePersisted(() => keysOf(prefix).filter((k) => isSettled(k.slice(prefix.length), transcript)));
}

function syncRejectedPrompts(sessionId: string, prompts: readonly RejectedPrompt[]): void {
  const before = storedRejected.get(sessionId);
  if (prompts.length === 0 && !before?.size) return;
  const prefix = rejectedPrefix(sessionId);
  // Left untracked when it isn't stored, so the next sync retries it.
  const stored = prompts.filter((prompt) => {
    if (before?.has(prompt.id)) return true;
    const transcript = readTranscript(sessionId);
    if (transcript && isSettled(prompt.id, transcript)) return false;
    const body = JSON.stringify({ savedAt: Date.now(), prompt } satisfies RejectedEntry);
    return storeWithEviction(prefix + prompt.id, body);
  });
  const ids = new Set(stored.map((p) => p.id));
  removePersisted(() => [...(before ?? [])].filter((id) => !ids.has(id)).map((id) => prefix + id));
  storedRejected.set(sessionId, ids);
}

/** An entry lasts as long as its transcript, or for two weeks without one. */
function withStoredRejectedPrompts(sessionId: string, state: AcpState, transcript: PersistedEntry | null): AcpState {
  const stored: RejectedPrompt[] = [];
  if (transcript) dropSettled(sessionId, transcript);
  for (const k of keysOf(rejectedPrefix(sessionId))) {
    const entry = parseEntry<RejectedEntry>(window.localStorage.getItem(k));
    if (entry?.prompt && (transcript || Date.now() - entry.savedAt <= 2 * STATE_TTL_MS)) stored.push(entry.prompt);
  }
  const ids = new Set(stored.map((p) => p.id));
  storedRejected.set(sessionId, ids);
  const rejectedPrompts = [...state.rejectedPrompts.filter((p) => !ids.has(p.id)), ...stored].sort((a, b) =>
    a.rejectedAt.localeCompare(b.rejectedAt),
  );
  // Those an older bundle left only in the transcript get their own entry.
  syncRejectedPrompts(sessionId, rejectedPrompts);
  return { ...state, rejectedPrompts };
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
const labelledKeys = (sessionId: string) => keysOf(labelledPrefix(sessionId));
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

// A row whose entry went past the cap: it stays on screen, unstored, and isn't written again.
const CAPPED = "capped";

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
        if (learned && !old) {
          labels.set(row.id, label);
          continue;
        }
        const savedAt = old?.savedAt ?? Date.now();
        const body = JSON.stringify({ savedAt, row: storedLabelledRow(row) } satisfies LabelledEntry);
        // Not tracked as stored when the write fails, so the next sync retries it.
        if (!(
          safeSetItem(key, body) ||
          (evictOldestPersistedAcpState(storageKey(sessionId)) && safeSetItem(key, body))
        )) {
          if (before) labels.set(row.id, before);
          continue;
        }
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
    for (const prefix of [
      PENDING_KEY_PREFIX,
      PENDING_DONE_KEY_PREFIX,
      REJECTED_KEY_PREFIX,
      UNSENT_KEY_PREFIX,
      QUEUE_CLEAR_PAUSE_KEY_PREFIX,
    ])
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
  const rows = readLabelledRows(sessionId);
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
      continue;
    }
    labels.set(row.id, storedLabelOf(row));
    if (!shown.has(row.id)) back.push(held);
  }
  return back.length > 0 ? { ...state, optimisticRows: state.optimisticRows.concat(back) } : state;
}

export function persistState(sessionId: string, state: AcpState, savedAt = Date.now()): void {
  const key = storageKey(sessionId);
  const stored = storedRejected.get(sessionId);
  const persisted = {
    ...toPersistedState(state, (id) => isDurable(sessionId, id)),
    rejectedPrompts: state.rejectedPrompts.filter((p) => !stored?.has(p.id)),
  };
  const rejected = state.rejectedPrompts.map((p) => p.id);
  const entry = { savedAt, state: persisted, rejected } satisfies PersistedEntry;
  const body = JSON.stringify(entry);
  // As reading does, so that a dismissal outlasts this transcript even when that is evicted.
  for (const label of state.dismissedLabels) storeDismissal(labelledKey(sessionId, label));
  // On a quota failure evict one entry and retry once; the cache is best effort.
  if (safeSetItem(key, body) || (evictOldestPersistedAcpState(key) && safeSetItem(key, body)))
    dropSettled(sessionId, entry);
}

// Rows with no user prompt and older history pending would open mid-turn. Drop the rows and cursor so replay
// reloads the transcript from the tail; folded control state keeps its own cursor and is untouched.
function reopenState(state: AcpState): AcpState {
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
    const parsed = readTranscript(sessionId);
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
    // Unconfirmed rows, rejected prompts and dismissed labels outlive a missing or evicted transcript.
    // The transcript's own list covers a marker that expired while the Session stayed open.
    const dismissedLabels = [...new Set([...(base?.dismissedLabels ?? []), ...readDismissedLabels(sessionId)])];
    const rejected = withStoredRejectedPrompts(
      sessionId,
      { ...(base ?? emptyAcpState()), dismissedLabels },
      base ? parsed : null,
    );
    const loaded = withStoredLabelledRows(
      sessionId,
      adoptPendingRows(sessionId, withStoredPendingRows(sessionId, rejected)),
    );
    const { queuedPrompts, rejectedPrompts, optimisticRows } = loaded;
    const kept = queuedPrompts.length + rejectedPrompts.length + optimisticRows.length + dismissedLabels.length;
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
    () => keysWithPrefix(REJECTED_KEY_PREFIX),
    () => keysWithPrefix(UNSENT_KEY_PREFIX),
  ]) {
    removePersisted(() =>
      keys().filter((k) => {
        const parsed = parseEntry(window.localStorage.getItem(k));
        if (!k.startsWith(REJECTED_KEY_PREFIX)) return !parsed || now - parsed.savedAt > STATE_TTL_MS;
        // The transcripts went first, so one that is left still needs its rejected prompts.
        const session = k.slice(REJECTED_KEY_PREFIX.length, k.lastIndexOf(":"));
        return !parsed || (now - parsed.savedAt > 2 * STATE_TTL_MS && !hasStored(storageKey(session)));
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

const storedSavedAt = (sessionId: string) => readTranscript(sessionId)?.savedAt ?? -Infinity;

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
  syncRejectedPrompts(sessionId, value.rejectedPrompts);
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
    storedRejected.clear();
    storedLabels.clear();
    storedDismissals.clear();
    pageQueueClearPauses.clear();
    removePersisted(persistedKeys);
    removePersisted(() => keysWithPrefix(PENDING_KEY_PREFIX));
    removePersisted(() => keysWithPrefix(PENDING_DONE_KEY_PREFIX));
    removePersisted(() => keysWithPrefix(REJECTED_KEY_PREFIX));
    removePersisted(() => keysWithPrefix(UNSENT_KEY_PREFIX));
    removePersisted(() => keysWithPrefix(QUEUE_CLEAR_PAUSE_KEY_PREFIX));
    removePersisted(() => keysWithPrefix(SCROLL_KEY_PREFIX));
  } else {
    stateCache.delete(sessionId);
    knownPendingIds.delete(sessionId);
    writtenPendingText.delete(sessionId);
    storedRejected.delete(sessionId);
    storedLabels.delete(sessionId);
    storedDismissals.delete(sessionId);
    pageQueueClearPauses.delete(sessionId);
    removePersisted(() => [
      storageKey(sessionId),
      ...keysWithPrefix(pendingPrefix(sessionId)),
      ...keysOf(rejectedPrefix(sessionId)),
      ...labelledKeys(sessionId),
      ...keysWithPrefix(donePrefix(sessionId)),
      ...keysWithPrefix(clearPausePrefix(sessionId)),
      SCROLL_KEY_PREFIX + sessionId,
    ]);
  }
}
