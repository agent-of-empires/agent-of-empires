// Structured view composer drafts in localStorage (`acp:draft:<session_id>`) with pub/sub for UI such as the sidebar draft dot.

import { useMemo, useSyncExternalStore } from "react";

import type { PromptAttachmentInput } from "./acpTypes";
import {
  clearAttachments,
  clearOwnAttachments,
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
import type { ComposeDrafts } from "./composeDrafts";

const DRAFT_KEY_PREFIX = "acp:draft:";
// Keep the unresolved save with this browser's draft across navigation and reload.
const SCHEDULE_ATTEMPT_KEY_PREFIX = "acp:draft-schedule:";
// Attachments use their own key: text writes are debounced per keystroke while attachments write on stage/remove.
// The value is a synchronous hint that a draft exists, for the sidebar dot and Put back, with the revision it came
// from. localStorage has no cross-tab transaction, so it can be wrong; a restore always reads IndexedDB, and only a
// newer clear overrides what it finds.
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
 *  so another tab can slip in between; the marker is only a hint. False only when the write failed. */
function writeMarker(sessionId: string, saved: boolean, rev: Revision): boolean {
  const current = readMarker(sessionId);
  if (current && compareRevisions(current.rev, rev) > 0) return true;
  const value = `${saved ? "S" : "C"}:${rev[0]}:${rev[1]}`;
  if (safeSetItem(attachmentKey(sessionId), value)) return true;
  // Storage refused the write; a leftover saved marker would keep the draft dot up, so drop it.
  if (!saved) safeRemoveItem(attachmentKey(sessionId));
  return false;
}

/** Drops the marker of this tab's own failed save. */
function dropMarkerAt(sessionId: string, rev: Revision): void {
  const current = readMarker(sessionId);
  if (current && compareRevisions(current.rev, rev) === 0) safeRemoveItem(attachmentKey(sessionId));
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
// Text this tab keeps over storage for this page's life, until this tab stores, sends or edits it: dictation that
// yielded to another tab's newer draft, or a write storage refused.
const yielded = new Map<string, string>();
// The Sessions whose kept text is a write storage refused, so it is not reported as saved.
const refused = new Set<string>();

/** Whether storage took the write. */
export function setDraft(sessionId: string, text: string): boolean {
  invalidateDiscard(sessionId);
  // A refused removal isn't "storage full", so only a refused write toasts.
  const ok = text.length === 0 || safeSetItem(draftKey(sessionId), text);
  const stored = text.length === 0 ? safeRemoveItem(draftKey(sessionId)) : ok;
  if (!ok) {
    // Surface one toast per session so the user knows unsent text is at risk.
    notifyDraftPersistFailure(sessionId);
    yielded.set(sessionId, text);
    refused.add(sessionId);
  } else {
    clearDraftPersistFailure(sessionId);
  }
  if (stored) {
    synced.set(sessionId, text);
    yielded.delete(sessionId);
    refused.delete(sessionId);
  }
  notify(sessionId);
  return stored;
}

/** The draft to open with: dictated text that yielded to another tab's draft, a write storage refused, else the
 *  stored one. After a refusal this tab's starting point for `saveOwnDraft` stays the text it last stored, so a later
 *  save retries the write. */
export function loadDraft(sessionId: string): string {
  invalidateDiscard(sessionId);
  const text = yielded.get(sessionId) ?? getDraft(sessionId);
  if (!refused.has(sessionId)) synced.set(sessionId, text);
  return text;
}

/** Saves this tab's text, unless storage now holds another tab's draft and this text is what this tab last loaded or
 *  stored, or `late`: written here by dictation rather than by an edit. An edit here, emptying included, still saves.
 *  False when storage refused to keep this tab's text. */
export function saveOwnDraft(sessionId: string, text: string, late = false): boolean {
  const own = synced.get(sessionId);
  const stored = getDraft(sessionId);
  // The refused text, unchanged, is no edit: once another tab stored a draft, it stays in this page.
  const unchangedRefusal = refused.has(sessionId) && yielded.get(sessionId) === text;
  if (stored !== (own ?? "") && (late || own === text || unchangedRefusal)) {
    if (!late) return !refused.has(sessionId);
    refused.delete(sessionId);
    if (text) yielded.set(sessionId, text);
    else yielded.delete(sessionId);
    notify(sessionId);
    return true;
  }
  return setDraft(sessionId, text) || text.length === 0;
}

/** Clears the draft just sent: in storage only while storage still holds what this tab last loaded or stored, so a
 *  newer draft another tab stored stays. */
export function clearSentDraft(sessionId: string): void {
  invalidateDiscard(sessionId);
  yielded.delete(sessionId);
  refused.delete(sessionId);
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
 *  the delete, no stale bytes remain but the fence is missing. */
async function recordClear(sessionId: string, rev: Revision): Promise<void> {
  try {
    await clearAttachments(sessionId, rev);
  } catch {
    await deleteAttachmentsUpTo(sessionId, rev);
    await clearAttachments(sessionId, rev).catch(() => {});
  }
}

/** Runs under a cross-tab lock where the browser has one, and plainly otherwise. */
async function withSessionLock(sessionId: string, fn: () => Promise<void>): Promise<void> {
  const locks = typeof navigator === "undefined" ? undefined : navigator.locks;
  if (!locks) return fn();
  await locks.request(`aoe-attachment-draft:${sessionId}`, fn);
}

/** Raises the marker to the stored state, tombstones included. Saves and clears end here once their
 *  IndexedDB transaction is done. */
async function reconcileMarker(sessionId: string): Promise<void> {
  try {
    await withSessionLock(sessionId, async () => {
      const state = await loadState(sessionId);
      if (!state) return;
      const current = readMarker(sessionId);
      const order = current ? compareRevisions(current.rev, state.rev) : -1;
      // Equal revisions differ only when a clear replaced the very files the marker names.
      if (order > 0 || (order === 0 && current?.saved === state.saved)) return;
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

// The revisions of the stored attachment state this tab wrote or restored for each Session, so a send can tell files
// another tab stored since from its own. A save that did not land is not among them.
const ownAttachmentRevs = new Map<string, Revision[]>();

/** The stored state is now at `rev`: older own revisions are superseded, newer ones stay. */
function adoptStoredRevision(sessionId: string, rev: Revision): void {
  const newer = (ownAttachmentRevs.get(sessionId) ?? []).filter((r) => compareRevisions(r, rev) > 0);
  ownAttachmentRevs.set(sessionId, [...newer, rev]);
}

/** One transaction clears the files stored at an own revision; if even a tombstone does not fit, one frees them. */
async function clearOwnStored(sessionId: string, own: readonly Revision[]): Promise<Revision | null> {
  try {
    return await clearOwnAttachments(sessionId, own);
  } catch {
    return clearOwnAttachments(sessionId, own, true);
  }
}

/** Clears the files just sent, unless storage holds files another tab stored since this tab last stored or restored
 *  them. The stored record decides, in the transaction, which revision the tombstone takes. */
export function clearSentAttachments(sessionId: string): Promise<void> {
  attachmentGenerations.set(sessionId, (attachmentGenerations.get(sessionId) ?? 0) + 1);
  return chainAttachmentWrite(sessionId, async () => {
    const own = ownAttachmentRevs.get(sessionId);
    if (!own) return;
    const cleared = await clearOwnStored(sessionId, own);
    if (cleared) {
      clearDraftPersistFailure(sessionId);
      if (writeMarker(sessionId, false, cleared)) notify(sessionId);
    }
    await reconcileMarker(sessionId);
  }).catch(() => {});
}

/** Resolves once the writes queued so far are done. A send marks its files cleared only then, so a refusal that asks
 *  sooner finds the box in use. */
export async function attachmentWritesSettled(sessionId: string): Promise<void> {
  await attachmentWrites.get(sessionId);
}

/** Null when the read failed, which is not the same as no draft: callers must not overwrite it. */
export async function getDraftAttachments(sessionId: string): Promise<PromptAttachmentInput[] | null> {
  try {
    // Queued writes land first, and a clear among them leaves nothing to restore.
    await attachmentWrites.get(sessionId);
    const record = await loadAttachments(sessionId);
    if (record) adoptStoredRevision(sessionId, record.rev);
    toastedRestoreSessions.delete(sessionId);
    // A clear marks itself before its transaction, so one newer than the record is a clear the tab closed on.
    const marker = readMarker(sessionId);
    if (record && marker && !marker.saved && compareRevisions(marker.rev, record.rev) > 0) return [];
    // A saved marker newer than the record stays: it may be another tab's save still in flight.
    const restored = Array.isArray(record?.attachments) ? record.attachments.filter(isPromptAttachmentInput) : [];
    if (hasDraftAttachments(sessionId) !== restored.length > 0) void reconcileMarker(sessionId);
    return restored;
  } catch {
    // Without IndexedDB every read fails, so only a Session marked as holding files has any to protect.
    return hasDraftAttachments(sessionId) ? null : [];
  }
}

// The bytes live in IndexedDB, together with the revision of the latest save or clear (a clear is
// a tombstone record); localStorage keeps only the marker, so `hasDraft` stays synchronous
// and a write in another tab still fires a `storage` event. A marker that cannot be written hides
// the draft from both, so it counts as a failed save.
/** Resolves true once this write is stored, whatever later writes do; false when it was refused or a newer write was
 *  already stored. `sentAt` puts back files refused after a send at that revision, so files another tab staged since
 *  win even when its marker was overwritten. After a later clear they need a newer revision. */
export function setDraftAttachments(
  sessionId: string,
  attachments: readonly PromptAttachmentInput[],
  sentAt?: Revision,
): Promise<boolean> {
  const generation = (attachmentGenerations.get(sessionId) ?? 0) + 1;
  attachmentGenerations.set(sessionId, generation);
  const marker = readMarker(sessionId);
  const clearedSince = sentAt && marker && !marker.saved && compareRevisions(marker.rev, sentAt) > 0;
  const rev = sentAt && !clearedSince ? sentAt : nextRevision();
  if (attachments.length === 0) {
    writeMarker(sessionId, false, rev);
    notify(sessionId);
    clearDraftPersistFailure(sessionId);
    // The delete may queue behind a save, so it only removes what existed when the clear happened.
    return chainAttachmentWrite(sessionId, async () => {
      await recordClear(sessionId, rev);
      await reconcileMarker(sessionId);
    }).then(
      () => true,
      () => false,
    );
  }
  const marked = writeMarker(sessionId, true, rev);
  notify(sessionId);
  return chainAttachmentWrite(sessionId, async () => {
    try {
      if (!marked) throw new Error("draft marker not written");
      const stored = await saveAttachments(sessionId, attachments, rev);
      if (stored) adoptStoredRevision(sessionId, rev);
      clearDraftPersistFailure(sessionId);
      await reconcileMarker(sessionId);
      return stored;
    } catch {
      // A newer write or a clear in this tab owns the state now, and must not be warned about.
      if (attachmentGenerations.get(sessionId) !== generation) {
        dropMarkerAt(sessionId, rev);
        await reconcileMarker(sessionId);
        notify(sessionId);
        return false;
      }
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
  // Kept text has no stored key, and a gone Session's discard Undo must not write its draft back.
  let kept = false;
  for (const sid of new Set([...yielded.keys(), ...discards.keys()])) {
    if (activeSessionIds.has(sid)) continue;
    kept = yielded.delete(sid) || kept;
    refused.delete(sid);
    invalidateDiscard(sid);
    discards.delete(sid);
  }
  if (toRemove.length > 0 || kept) notify(null);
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

/** Whether there is draft text: what Compose can show and send, which leaves staged files out. */
export function hasDraftText(sessionId: string): boolean {
  return !!getDraft(sessionId) || yielded.has(sessionId);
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

// A fresh token on every write and opening of a Session's draft, from either view, so a discard's Undo can tell it
// is stale.
const discards = new Map<string, { at: object; dismiss?: () => void }>();

function invalidateDiscard(sessionId: string): void {
  const last = discards.get(sessionId);
  discards.set(sessionId, { at: {} });
  last?.dismiss?.();
}

/** The agent terminal's Compose draft: the Session's text draft, shared with the Structured view. */
export function agentComposeDrafts(sessionId: string): ComposeDrafts {
  const only = new Set([sessionId]);
  const save = (text: string, late: boolean) => {
    invalidateDiscard(sessionId);
    return saveOwnDraft(sessionId, text, late);
  };
  // Text kept only in this page, refused or yielded to another tab, is not saved.
  const stored = () => !yielded.has(sessionId);
  return {
    read: () => ({ text: loadDraft(sessionId), stored: stored() }),
    save: (text) => save(text, false),
    saveLate: (text) => save(text, true) && stored(),
    clearSent: () => clearSentDraft(sessionId),
    markOpened: () => invalidateDiscard(sessionId),
    discard: (text, offerUndo) => {
      const pageOnly = yielded.get(sessionId) === text;
      const wasRefused = refused.has(sessionId);
      if (!pageOnly && getDraft(sessionId) !== text) return;
      clearSentDraft(sessionId);
      const at = discards.get(sessionId)?.at ?? {};
      // Another tab's stored draft stays: the Undo of text kept only here puts it back only here.
      const storedThen = getDraft(sessionId);
      const dismiss = offerUndo(() => {
        if (discards.get(sessionId)?.at !== at) return;
        if (!pageOnly) return void (!hasDraftText(sessionId) && setDraft(sessionId, text));
        if (getDraft(sessionId) !== storedThen || yielded.has(sessionId)) return;
        yielded.set(sessionId, text);
        if (wasRefused) refused.add(sessionId);
        notify(sessionId);
      });
      discards.set(sessionId, { at, dismiss });
    },
    subscribe: (cb) => subscribeDrafts(cb, only),
    has: () => hasDraftText(sessionId),
  };
}

/** Puts a Compose draft from before Compose shared this draft into it, after any text already there, so neither is
 *  lost. Whether storage holds both. */
export function adoptComposeDraft(sessionId: string, text: string): boolean {
  const current = getDraft(sessionId);
  if (!text.trim() || current === text || current.endsWith(`\n\n${text}`)) return true;
  return safeSetItem(draftKey(sessionId), current ? `${current}\n\n${text}` : text);
}
