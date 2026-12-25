// Structured view composer drafts in localStorage (`acp:draft:<session_id>`) with pub/sub for UI such as the sidebar draft dot.

import { useMemo, useSyncExternalStore } from "react";

import type { PromptAttachmentInput } from "./acpTypes";
import {
  clearAttachments,
  deleteAttachmentsUpTo,
  listAttachmentSessionIds,
  loadAttachments,
  nextRevision,
  saveAttachments,
  compareRevisions,
  loadState,
  deleteLegacyDatabase,
  type Revision,
} from "./attachmentStore";
import { safeGetItem, safeRemoveItem, safeSetItem } from "./safeStorage";
import { toastBus } from "./toastBus";

const DRAFT_KEY_PREFIX = "acp:draft:";
// Keep the unresolved save with this browser's draft across navigation and reload.
const SCHEDULE_ATTEMPT_KEY_PREFIX = "acp:draft-schedule:";
// Attachments use their own key: text writes are debounced per keystroke while attachments write on stage/remove.
// The value says whether a draft exists, and carries the revision of the latest save or clear, so
// operations from any tab order against it: a late older save cannot resurrect a cleared draft,
// and a failed save cannot clobber a newer one. The IndexedDB record holds only the bytes and is
// cleanup-only without a saved marker, so an aborted delete cannot bring a sent draft back.
const ATTACHMENT_KEY_PREFIX = "acp:draft-attachments-v2:";
// First-version keys (bare `1` markers or inline JSON): other tabs may still write them, nothing here reads them.
const LEGACY_ATTACHMENT_KEY_PREFIX = "acp:draft-attachments:";

interface AttachmentMarker {
  saved: boolean;
  rev: Revision;
}

/** `S:<clock>:<tab>` saved, `C:<clock>:<tab>` cleared. */
function parseMarker(raw: string | null): AttachmentMarker | null {
  const m = raw?.match(/^([SC]):([0-9.e+]+):([^:]*)$/);
  if (!m) return null;
  return { saved: m[1] === "S", rev: [Number(m[2]), m[3] ?? ""] };
}

function readMarker(sessionId: string): AttachmentMarker | null {
  return parseMarker(safeGetItem(attachmentKey(sessionId)));
}

/** Writes the marker unless a newer one is there. The read and the write are separate storage calls,
 *  so another tab can slip in between; `reconcileMarker` repairs that. False only when the write failed. */
function writeMarker(sessionId: string, saved: boolean, rev: Revision): boolean {
  const current = readMarker(sessionId);
  if (current && compareRevisions(current.rev, rev) > 0) return true;
  const value = `${saved ? "S" : "C"}:${rev[0]}:${rev[1]}`;
  if (safeSetItem(attachmentKey(sessionId), value)) return true;
  // Storage refused the write; a leftover saved marker would resurrect the draft, so drop it.
  if (!saved) safeRemoveItem(attachmentKey(sessionId));
  return false;
}

// Sessions that already toasted "storage full"; a successful write re-arms the toast.
const toastedSessions = new Set<string>();

function notifyDraftPersistFailure(sessionId: string): void {
  if (toastedSessions.has(sessionId)) return;
  toastedSessions.add(sessionId);
  toastBus.handler?.error("Storage full: unsent draft not saved. Free space or copy your draft elsewhere.");
}

const toastedRestoreSessions = new Set<string>();

/** A failed read is not "no draft", so say so: nothing staged now will be saved either. */
export function notifyAttachmentRestoreFailure(sessionId: string): void {
  if (toastedRestoreSessions.has(sessionId)) return;
  toastedRestoreSessions.add(sessionId);
  toastBus.handler?.error("Could not load saved attachments. Files you attach now will not survive a reload.");
}

function clearDraftPersistFailure(sessionId: string): void {
  toastedSessions.delete(sessionId);
}

function draftKey(sessionId: string): string {
  return `${DRAFT_KEY_PREFIX}${sessionId}`;
}

function attachmentKey(sessionId: string): string {
  return `${ATTACHMENT_KEY_PREFIX}${sessionId}`;
}

function sessionIdFromKey(key: string): string | null {
  if (key.startsWith(DRAFT_KEY_PREFIX)) return key.slice(DRAFT_KEY_PREFIX.length);
  if (key.startsWith(SCHEDULE_ATTEMPT_KEY_PREFIX)) return key.slice(SCHEDULE_ATTEMPT_KEY_PREFIX.length);
  if (key.startsWith(ATTACHMENT_KEY_PREFIX)) return key.slice(ATTACHMENT_KEY_PREFIX.length);
  return null;
}

type Listener = () => void;

// Optional session id filter per listener; null fires on any change, including a cross-tab clear.
const localListeners = new Map<Listener, ReadonlySet<string> | null>();

function notify(sessionId: string | null) {
  for (const [cb, filter] of localListeners) {
    if (filter === null || sessionId === null || filter.has(sessionId)) cb();
  }
}

export function __resetDraftPersistFailureNotifications(): void {
  toastedSessions.clear();
  toastedRestoreSessions.clear();
}

export function getDraft(sessionId: string): string {
  return safeGetItem(draftKey(sessionId)) ?? "";
}

// The text this tab last loaded or stored for each Session. Storage is shared by every tab, so `saveOwnDraft` uses it
// to tell another tab's newer draft from one this tab wrote.
const synced = new Map<string, string>();
// Dictated text that yielded to another tab's newer draft, kept for this page's life until this tab sends or edits it.
const yielded = new Map<string, string>();

/** Whether storage took the write. */
export function setDraft(sessionId: string, text: string): boolean {
  // A refused removal isn't "storage full", so only a refused write toasts.
  const ok = text.length === 0 || safeSetItem(draftKey(sessionId), text);
  const stored = text.length === 0 ? safeRemoveItem(draftKey(sessionId)) : ok;
  if (!ok) {
    // Surface one toast per session so the user knows unsent text is at risk.
    notifyDraftPersistFailure(sessionId);
  } else {
    clearDraftPersistFailure(sessionId);
  }
  if (stored) {
    synced.set(sessionId, text);
    yielded.delete(sessionId);
  }
  notify(sessionId);
  return stored;
}

/** The draft to open with, as this tab's starting point for `saveOwnDraft`: dictated text that yielded to another
 *  tab's draft, else the stored one. */
export function loadDraft(sessionId: string): string {
  const text = yielded.get(sessionId) ?? getDraft(sessionId);
  synced.set(sessionId, text);
  return text;
}

/** Saves this tab's text, unless storage now holds another tab's draft and this text is what this tab last loaded or
 *  stored, or `late`: written here by dictation rather than by an edit. An edit here, emptying included, still saves. */
export function saveOwnDraft(sessionId: string, text: string, late = false): void {
  const own = synced.get(sessionId);
  const stored = getDraft(sessionId);
  if (stored !== (own ?? "") && (late || own === text)) {
    if (!late) return;
    if (text) yielded.set(sessionId, text);
    else yielded.delete(sessionId);
    return notify(sessionId);
  }
  setDraft(sessionId, text);
}

/** Clears the draft just sent: in storage only while storage still holds what this tab last loaded or stored, so a
 *  newer draft another tab stored stays. */
export function clearSentDraft(sessionId: string): void {
  yielded.delete(sessionId);
  const own = synced.get(sessionId);
  if (own === undefined || getDraft(sessionId) === own) return void setDraft(sessionId, "");
  // Not this tab's to clear: the empty box then saves nothing over it.
  synced.set(sessionId, "");
  notify(sessionId);
}

/** The stored draft is another tab's: not what this tab last loaded or stored, which an edit here is about to
 *  replace. */
export function draftFromAnotherTab(sessionId: string): boolean {
  return getDraft(sessionId) !== (synced.get(sessionId) ?? "");
}

export function clearDraft(sessionId: string): void {
  setDraft(sessionId, "");
}

export function clearSessionDraft(sessionId: string): void {
  safeRemoveItem(`${SCHEDULE_ATTEMPT_KEY_PREFIX}${sessionId}`);
  clearDraft(sessionId);
}

export interface ScheduleAttempt {
  id: string;
  text: string;
  dueAt: string | null;
  sessionId: string;
}

function parseScheduleAttempt(raw: string | null, sessionId: string): ScheduleAttempt | undefined {
  if (raw === null) return undefined;
  try {
    const value: Partial<ScheduleAttempt> | null = JSON.parse(raw);
    if (
      value?.sessionId === sessionId &&
      typeof value.id === "string" &&
      typeof value.text === "string" &&
      (value.dueAt === null || (typeof value.dueAt === "string" && Number.isFinite(Date.parse(value.dueAt))))
    ) {
      return { id: value.id, text: value.text, dueAt: value.dueAt, sessionId };
    }
  } catch {
    // A malformed entry cannot identify a retry.
  }
  return undefined;
}

export function getScheduleAttempt(sessionId: string): ScheduleAttempt | undefined {
  return parseScheduleAttempt(safeGetItem(`${SCHEDULE_ATTEMPT_KEY_PREFIX}${sessionId}`), sessionId);
}

export function useScheduleAttempt(sessionId: string): ScheduleAttempt | undefined {
  const raw = useSyncExternalStore(
    subscribeDrafts,
    () => safeGetItem(`${SCHEDULE_ATTEMPT_KEY_PREFIX}${sessionId}`),
    () => null,
  );
  return useMemo(() => parseScheduleAttempt(raw, sessionId), [raw, sessionId]);
}

export function saveScheduleAttempt(attempt: ScheduleAttempt): boolean {
  const { sessionId, text } = attempt;
  if (getDraft(sessionId) !== text && !setDraft(sessionId, text)) return false;
  if (!safeSetItem(`${SCHEDULE_ATTEMPT_KEY_PREFIX}${sessionId}`, JSON.stringify(attempt))) {
    notifyDraftPersistFailure(sessionId);
    return false;
  }
  notify(sessionId);
  return true;
}

export function clearScheduleAttempt(attempt: ScheduleAttempt): boolean {
  const { sessionId, id } = attempt;
  if (getScheduleAttempt(sessionId)?.id !== id || !safeRemoveItem(`${SCHEDULE_ATTEMPT_KEY_PREFIX}${sessionId}`)) {
    return false;
  }
  notify(sessionId);
  return true;
}

function isPromptAttachmentKind(kind: unknown): kind is PromptAttachmentInput["kind"] {
  return kind === "image" || kind === "audio" || kind === "resource";
}

function isPromptAttachmentInput(v: unknown): v is PromptAttachmentInput {
  if (!v || typeof v !== "object" || Array.isArray(v)) return false;
  const r = v as Record<string, unknown>;
  return (
    isPromptAttachmentKind(r.kind) &&
    typeof r.mimeType === "string" &&
    typeof r.dataB64 === "string" &&
    (r.name === undefined || typeof r.name === "string")
  );
}

/** Records a clear as a tombstone; when even that does not fit the quota, frees the stale bytes
 *  and retries it, so a draft that was cleared or failed to save cannot linger until its session
 *  goes. The tombstone is what rejects an older save, so if the retry fails or the tab dies after
 *  the delete, no stale bytes remain but the fence is missing. Resolves false when nothing was cleared, which with
 *  `onlyAt` includes files stored at another revision, checked inside the transaction. */
async function recordClear(sessionId: string, rev: Revision, onlyAt?: Revision): Promise<boolean> {
  try {
    return await clearAttachments(sessionId, rev, onlyAt);
  } catch {
    const deleted = await deleteAttachmentsUpTo(sessionId, rev, undefined, onlyAt);
    if (deleted) await clearAttachments(sessionId, rev, onlyAt).catch(() => {});
    return deleted;
  }
}

/** After a refused clear, points the marker back at the files that stay, unless a newer write in this tab has
 *  replaced the clear's own marker since. */
async function restoreMarkerAfterRefusedClear(sessionId: string, clearRev: Revision): Promise<void> {
  try {
    await withSessionLock(sessionId, async () => {
      const state = await loadState(sessionId);
      const current = readMarker(sessionId);
      if (!state?.saved || !current || compareRevisions(current.rev, clearRev) !== 0) return;
      safeSetItem(attachmentKey(sessionId), `S:${state.rev[0]}:${state.rev[1]}`);
      notify(sessionId);
    });
  } catch {
    // IndexedDB unavailable; reconcileMarker has the same fallback.
  }
}

/** Runs under a cross-tab lock where the browser has one, and plainly otherwise. */
async function withSessionLock(sessionId: string, fn: () => Promise<void>): Promise<void> {
  const locks = typeof navigator === "undefined" ? undefined : navigator.locks;
  if (!locks) return fn();
  await locks.request(`aoe-attachment-draft:${sessionId}`, fn);
}

/** Makes the marker at least as new as the stored state. Every operation ends here once its
 *  IndexedDB transaction is done, so a marker clobbered by an interleaved write in another tab
 *  converges to the newest committed draft or clear: the stored revision (tombstones included)
 *  is the authoritative order. */
async function reconcileMarker(sessionId: string): Promise<void> {
  try {
    await withSessionLock(sessionId, async () => {
      const state = await loadState(sessionId);
      if (!state) return;
      const current = readMarker(sessionId);
      if (current && compareRevisions(current.rev, state.rev) >= 0) return;
      if (writeMarker(sessionId, state.saved, state.rev)) notify(sessionId);
    });
  } catch {
    // IndexedDB unavailable; the marker keeps what the operation itself wrote.
  }
}

// Per-session write chain so an older write can never land after a newer one.
const attachmentWrites = new Map<string, Promise<void>>();
// Latest write per session, so a failed older write can tell it was superseded.
const attachmentGenerations = new Map<string, number>();

function chainAttachmentWrite<T>(sessionId: string, write: () => Promise<T>): Promise<T> {
  const next = (attachmentWrites.get(sessionId) ?? Promise.resolve()).then(write);
  const tail = next.then(
    () => {},
    () => {},
  );
  attachmentWrites.set(sessionId, tail);
  void tail.then(() => {
    if (attachmentWrites.get(sessionId) === tail) attachmentWrites.delete(sessionId);
  });
  return next;
}

// The revision of the attachment state this tab last stored or restored for each Session, so a send can tell files
// another tab stored since from its own.
const ownAttachmentRevs = new Map<string, Revision>();

/** Clears the files just sent, unless storage holds files another tab stored since this tab last stored or restored
 *  them. That decision stays, so the next send leaves them too. */
export async function clearSentAttachments(sessionId: string): Promise<boolean> {
  const marker = readMarker(sessionId);
  const own = ownAttachmentRevs.get(sessionId);
  if (marker?.saved && (!own || compareRevisions(own, marker.rev) !== 0)) return false;
  return setDraftAttachments(sessionId, [], own ?? [0, ""]);
}

/** Null when the read failed, which is not the same as no draft: callers must not overwrite it. */
export async function getDraftAttachments(sessionId: string): Promise<PromptAttachmentInput[] | null> {
  if (!hasDraftAttachments(sessionId)) return [];
  try {
    // Queued writes land first, and a clear among them leaves nothing to restore.
    await attachmentWrites.get(sessionId);
    const marker = readMarker(sessionId);
    if (!marker?.saved) return [];
    const record = await loadAttachments(sessionId);
    if (record) ownAttachmentRevs.set(sessionId, record.rev);
    toastedRestoreSessions.delete(sessionId);
    const restored = Array.isArray(record?.attachments) ? record.attachments.filter(isPromptAttachmentInput) : [];
    // A saved marker over a tombstone (an interrupted tab never repaired it) would keep the draft dot up.
    if (restored.length === 0) void reconcileMarker(sessionId);
    return restored;
  } catch {
    return null;
  }
}

// The bytes live in IndexedDB, together with the revision of the latest save or clear (a clear is
// a tombstone record); localStorage keeps only the marker, so `hasDraft` stays synchronous
// and a write in another tab still fires a `storage` event. A marker that cannot be written
// makes the record undiscoverable, so it counts as a failed save.
/** Resolves true once this write is stored, whatever later writes do; false when it was refused or a newer write was
 *  already stored. A clear with `onlyStoredRev` leaves files stored at any other revision. */
export function setDraftAttachments(
  sessionId: string,
  attachments: readonly PromptAttachmentInput[],
  onlyStoredRev?: Revision,
): Promise<boolean> {
  const generation = (attachmentGenerations.get(sessionId) ?? 0) + 1;
  attachmentGenerations.set(sessionId, generation);
  const rev = nextRevision();
  ownAttachmentRevs.set(sessionId, rev);
  if (attachments.length === 0) {
    writeMarker(sessionId, false, rev);
    notify(sessionId);
    clearDraftPersistFailure(sessionId);
    // The delete may queue behind a save, so it only removes what existed when the clear happened.
    return chainAttachmentWrite(sessionId, async () => {
      const cleared = await recordClear(sessionId, rev, onlyStoredRev);
      if (onlyStoredRev && !cleared) {
        await restoreMarkerAfterRefusedClear(sessionId, rev);
        return false;
      }
      await reconcileMarker(sessionId);
      return true;
    }).catch(() => false);
  }
  const marked = writeMarker(sessionId, true, rev);
  notify(sessionId);
  return chainAttachmentWrite(sessionId, async () => {
    try {
      if (!marked) throw new Error("draft marker not written");
      const stored = await saveAttachments(sessionId, attachments, rev);
      clearDraftPersistFailure(sessionId);
      await reconcileMarker(sessionId);
      return stored;
    } catch {
      // A newer write or a clear in this tab owns the state now, and must not be warned about.
      if (attachmentGenerations.get(sessionId) !== generation) return false;
      // Exact-or-none: replace this write's record with a clear at its revision, which leaves any
      // newer state (another tab's draft) alone.
      await recordClear(sessionId, rev).catch(() => {});
      writeMarker(sessionId, false, rev);
      notifyDraftPersistFailure(sessionId);
      notify(sessionId);
      await reconcileMarker(sessionId);
      return false;
    }
  });
}

/** Restores for one session run one at a time, so a replacement mount reads only after the
 *  previous mount's reconciliation has queued its write. */
const restoreLocks = new Map<string, Promise<void>>();

export function exclusiveRestore(sessionId: string, restore: () => Promise<void>): Promise<void> {
  const run = (restoreLocks.get(sessionId) ?? Promise.resolve()).then(restore);
  const tail = run.catch(() => {});
  restoreLocks.set(sessionId, tail);
  void tail.then(() => {
    if (restoreLocks.get(sessionId) === tail) restoreLocks.delete(sessionId);
  });
  return run;
}

export function hasDraftAttachments(sessionId: string): boolean {
  return readMarker(sessionId)?.saved === true;
}

/** The Sessions with a draft or draft attachments stored in this browser. */
export function storedDraftSessionIds(): string[] {
  const ids: string[] = [];
  try {
    for (let i = 0; i < window.localStorage.length; i++) {
      const sid = sessionIdFromKey(window.localStorage.key(i) ?? "");
      if (sid !== null) ids.push(sid);
    }
  } catch {
    // Storage unavailable.
  }
  return ids;
}

// Remove drafts for sessions not in the active set (deleted in another tab or device). `cutoff` is when the stored
// Sessions were recorded, before the first session list: an attachment record saved since then stays.
export function sweepOrphanDrafts(activeSessionIds: ReadonlySet<string>, cutoff = Date.now()): void {
  if (typeof window === "undefined") return;
  const toRemove: string[] = [];
  const legacy: string[] = [];
  try {
    for (let i = 0; i < window.localStorage.length; i++) {
      const k = window.localStorage.key(i);
      if (!k) continue;
      const sid = sessionIdFromKey(k);
      if (sid === null) {
        if (k.startsWith(LEGACY_ATTACHMENT_KEY_PREFIX)) legacy.push(k);
        continue;
      }
      if (!activeSessionIds.has(sid)) toRemove.push(k);
    }
    for (const k of [...toRemove, ...legacy]) window.localStorage.removeItem(k);
  } catch {
    // localStorage blocked; the sweep is best-effort.
  }
  if (toRemove.length > 0) notify(null);
  void sweepOrphanAttachmentRecords(activeSessionIds, cutoff);
  void deleteLegacyDatabase().catch(() => {});
}

async function sweepOrphanAttachmentRecords(activeSessionIds: ReadonlySet<string>, cutoff: number): Promise<void> {
  // A gone Session's record predates the load. One saved since has a newer revision, even while its marker has yet
  // to reach this tab (a tie goes to its tab id), so the delete leaves it.
  const upTo = [cutoff, ""] as const;
  try {
    for (const sid of await listAttachmentSessionIds()) {
      // A marker means a Session first stored after the keep set was built; a gone one's went just before.
      if (activeSessionIds.has(sid) || readMarker(sid)) continue;
      // Asked again inside the delete, for a save whose revision a clock set back put below the cutoff.
      await chainAttachmentWrite(sid, () => deleteAttachmentsUpTo(sid, upTo, () => readMarker(sid) !== null));
    }
  } catch {
    // IndexedDB unavailable; the sweep is best-effort.
  }
}

export function hasDraft(sessionId: string): boolean {
  const v = safeGetItem(draftKey(sessionId));
  if (v !== null && v.length > 0) return true;
  // Dictated text this tab kept over another tab's draft, which that tab may have sent since.
  if (yielded.has(sessionId)) return true;
  // Attachment-only drafts are unsent work too.
  return hasDraftAttachments(sessionId);
}

export function subscribeDrafts(cb: Listener, filter: ReadonlySet<string> | null = null): () => void {
  localListeners.set(cb, filter);
  const onStorage = (e: StorageEvent) => {
    // A null key means localStorage.clear() in another tab.
    if (e.key === null) {
      cb();
      return;
    }
    const sid = sessionIdFromKey(e.key);
    if (sid === null) return;
    if (filter === null || filter.has(sid)) cb();
  };
  window.addEventListener("storage", onStorage);
  return () => {
    localListeners.delete(cb);
    window.removeEventListener("storage", onStorage);
  };
}

export function useHasDraftForSessions(sessionIds: readonly string[]): boolean {
  // A stable primitive key so getSnapshot doesn't tear.
  const ids = sessionIds.join("|");
  const subscribe = useMemo(() => {
    const filter = new Set(ids ? ids.split("|").filter(Boolean) : []);
    return (cb: Listener) => subscribeDrafts(cb, filter);
  }, [ids]);
  return useSyncExternalStore(
    subscribe,
    () => {
      for (const id of ids ? ids.split("|") : []) {
        if (id && hasDraft(id)) return true;
      }
      return false;
    },
    () => false,
  );
}
