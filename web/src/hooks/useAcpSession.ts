// Structured view session: reduces the ACP stream into AcpState and exposes the user's actions.
// Failed actions surface through transient interaction errors without replacing operation diagnostics.

import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useReducer,
  useRef,
  useSyncExternalStore,
  type Dispatch,
} from "react";
import { flushSync } from "react-dom";
import {
  emptyAcpState,
  nativeInputAvailable,
  canDecideRequest,
  canSubmitPromptIntent,
  PROMPT_ORIGIN_HEADERS,
  SANDBOX_LOGIN_REQUIRED_CODE,
  ElicitationBusyError,
  type AcpAttachment,
  type AcpState,
  type ApprovalDecision,
  type ElicitationResolution,
  type PromptAttachmentInput,
  type QueuedPrompt,
  type RejectedPrompt,
  type StartupCause,
} from "../lib/acpTypes";
import {
  cancelSubagent,
  clearServerQueue,
  editServerQueuedPrompt,
  enqueueServerPrompt,
  listServerQueue,
  loadStoredAttachment,
  removeServerQueuedPrompt,
  keepServerQueuedPrompt,
  reportAcpInteraction,
  setSessionSnooze,
  WRITE_RECEIPT_DEADLINE_MS,
  type RuntimeCursor,
  type ServerQueuedPrompt,
} from "../lib/api";
import { classifyResolveResponse, reducer, type Action } from "./acpSession/reducer";
import { ACP_MAX_RETRIES, useAcpConnection } from "./acpSession/useAcpConnection";
import { useRetryStop } from "./acpSession/useRetryStop";
import type { SessionStopAttempt } from "./useSessions";
import {
  cacheGet,
  cacheSet,
  flushPersist,
  isQueuedReplayBlocked,
  onQueueClearRelease,
  persistQueueClearPause,
  sweepExpiredStorage,
  withQueueClearPauses,
  registerLiveAcpActions,
  ownsLiveAcpActions,
  NATIVE_INPUT_UNCONFIRMED,
} from "./acpSession/stateCache";
import { setLiveQueueCount } from "../lib/acpStateStorage";
import { newRandomId } from "../lib/randomId";
import { reportSendFailure } from "../lib/sendFailure";
import { reportError } from "../lib/toastBus";
import { useLatestRef } from "./useLatestRef";

export { reducer, transcriptDeltaAction, type Action } from "./acpSession/reducer";
export {
  clearAcpCache,
  useActivity,
  useBackgroundAgents,
  useBackgroundTasks,
  useSubagents,
  useLifecycleRuns,
  useWorkflowRuns,
} from "./acpSession/stateCache";

type PromptSendResult =
  | { kind: "dispatched" }
  | { kind: "queued"; queuedId: string; submissionId: string }
  /** 503 `worker_not_ready`: the daemon resumed, the worker did not arrive, and nothing was
   *  published. The caller owns the text and must re-queue it. */
  | { kind: "worker_not_ready" }
  /** 409 `queued_prompt_gone`: the drain or another tab already delivered the named queue row. */
  | { kind: "queued_gone" }
  /** A replayed receipt recorded a removal, so this prompt never runs and its row never lands. */
  | { kind: "cleared" }
  /** A replayed receipt says delivery is unknown: the row stays labelled Not confirmed. */
  | { kind: "unconfirmed"; message: string; reason: string }
  /** No answer after the same-id retry, or a 5xx: the Daemon may have admitted it. `message` is the strip's error,
   *  `reason` the shorter one a labelled row shows; the caller raises whichever applies. */
  | { kind: "retryable_failure"; message: string | null; reason: string }
  /** A 4xx: the Daemon refused it. */
  | { kind: "non_retryable_failure"; message: string | null; reason: string };

/** What one send did, and where it left its text. `message` says why a send failed when the sender knows. */
export type PromptSendOutcome =
  /** The Daemon took it; `promptId` is the id its row lands under. `queued` says it waits for the running turn, and
   *  `edited` is its text when that was changed before it went out. */
  | { kind: "accepted"; promptId: string; queued: boolean; edited?: string }
  /** Nothing ran and the caller has nothing to restore: a queue retry row holds the text, or it was removed. */
  | { kind: "refused"; message: string | null }
  /** Refused, and nowhere but `rowId`'s transcript row, which looks sent until the caller restores the text, which
   *  removes the row, or marks it Not sent. The caller shows `message` as an error when no label says why, or `reason`
   *  on the row it marks. */
  | {
      kind: "unsent";
      text: string;
      attachments?: PromptAttachmentInput[];
      rowId: string | null;
      message: string | null;
      reason: string;
    }
  /** The Daemon may still run it, and a resend would be a new prompt: its row is labelled unconfirmed, or its removal
   *  has no answer yet. */
  | { kind: "uncertain"; rowId: string; message: string | null };

/** How a prompt's attachments show on its transcript row before the server's row replaces it. */
function attachmentPreviews(attachments: PromptAttachmentInput[] | undefined): AcpAttachment[] {
  return (attachments ?? []).map((a, i) => ({
    id: `local-${Date.now()}-${i}`,
    kind: a.kind,
    mimeType: a.mimeType,
    name: a.name,
    size: Math.floor((a.dataB64.replace(/=+$/, "").length * 3) / 4),
    url: `data:${a.mimeType};base64,${a.dataB64}`,
  }));
}

/** `/acp/prompt` 202 body (Rust `PromptDispatchResponse`). */
interface PromptDispatchBody {
  disposition?: "sent" | "steered" | "queued" | "replayed";
  outcome?: "queued" | "delivered" | "cleared" | "delivery_unknown";
  queued_id?: string;
}

function initialState(sessionId: string | null): AcpState {
  return (sessionId ? cacheGet(sessionId) : undefined) ?? emptyAcpState();
}

function acpUrl(sessionId: string, path: string): string {
  return `/api/sessions/${encodeURIComponent(sessionId)}/acp/${path}`;
}

function jsonPost(body: unknown, headers: Record<string, string> = {}): RequestInit {
  return { method: "POST", headers: { "Content-Type": "application/json", ...headers }, body: JSON.stringify(body) };
}

async function safeText(res: Response, limit = 200): Promise<string> {
  try {
    return (await res.text()).slice(0, limit);
  } catch {
    return "";
  }
}

/** Shown when the daemon kept a prompt because the session's `before_start` hook failed: plain words, never the hook's output. */
const HOOK_FAILED_QUEUED_MESSAGE =
  "The session's before_start hook failed; your message is queued and will be sent when it works.";

type KeptPrompt = {
  queuedId: string;
  message: string;
  cause: StartupCause | null;
};

/** The queue id of a prompt the daemon kept until the session can launch (sandbox login or `before_start` hook), with what to tell the user. */
function keptPrompt(status: number, body: string): KeptPrompt | undefined {
  try {
    const parsed = JSON.parse(body) as {
      error?: unknown;
      queued_id?: unknown;
      message?: unknown;
      command?: unknown;
      profile?: unknown;
    };
    if (typeof parsed.queued_id !== "string") return undefined;
    if (status === 409 && parsed.error === SANDBOX_LOGIN_REQUIRED_CODE) {
      return {
        queuedId: parsed.queued_id,
        message: typeof parsed.message === "string" ? parsed.message : "",
        cause: {
          kind: "sandbox_login_required",
          // Present only when the recovery needs `--command`; the login the banner starts takes it.
          ...(typeof parsed.command === "string" && { command: parsed.command }),
          // Present only for a session of another profile than the daemon's; the login runs in that profile's file.
          ...(typeof parsed.profile === "string" && { profile: parsed.profile }),
        },
      };
    }
    if (status === 502 && parsed.error === "before_start_hook_failed") {
      return {
        queuedId: parsed.queued_id,
        message: HOOK_FAILED_QUEUED_MESSAGE,
        cause: null,
      };
    }
  } catch {
    // Not JSON: a plain-text error.
  }
  return undefined;
}

function describeError(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

/** Return a POST's user-facing failure, calling `onFail` before the caller reports it. */
async function postErrorMessage(
  url: string,
  init: RequestInit,
  [verb, gerund]: [string, string],
  onFail?: () => void,
): Promise<string | null> {
  try {
    const res = await fetch(url, init);
    if (res.ok) return null;
    const detail = await safeText(res);
    onFail?.();
    return `Could not ${verb} (${res.status}). ${detail}`.trim();
  } catch (e) {
    onFail?.();
    return `Network error ${gerund}: ${describeError(e)}`;
  }
}

// POSTs of queued rows belong to the Session, not to a mounted hook. Re-sends of rows the server
// never confirmed and prompts queued while open run one after another, and each skips a row an
// earlier one posted. A removal or edit meanwhile finds no row on the server yet, so it is applied
// to the POST, or after it when the POST was already in flight.
interface QueuePosts {
  tail: Promise<unknown>;
  posting?: { id: string; controller: AbortController; retired?: boolean };
  posted: Set<string>;
  removed: Set<string>;
  /** Removals the Daemon confirmed. No POST of theirs can bring the row back. */
  taken: Set<string>;
  edited: Map<string, { text: string; confirm: () => void }>;
}
const queuePosts = new Map<string, QueuePosts>();
const DELIVERY_UNKNOWN_MESSAGE = "The Daemon could not confirm delivery of this prompt.";
const QUEUE_POST_FAILED = "Couldn't queue your message on the server; it may not send. Remove it and try again.";
const QUEUE_EDIT_FAILED = "The Daemon could not save the queued prompt edit.";
const QUEUE_REMOVE_FAILED = "Could not remove the queued message. It may still be sent.";
let queueRemovals = 0;

type QueueClearState = "pending" | "unconfirmed" | "resumable";
interface QueueAdmissionOrder {
  pending: Set<string>;
  clear?: {
    ids: ReadonlySet<string>;
    deferred: Set<string>;
    state: QueueClearState;
    allowAdmission: Promise<boolean>;
    resume: () => void;
  };
  lastSend?: Promise<void>;
  waiting: Map<string, string>;
}
const queueAdmissionOrder = new Map<string, QueueAdmissionOrder>();
const queueClearListeners = new Set<() => void>();

function subscribeQueueClears(listener: () => void): () => void {
  queueClearListeners.add(listener);
  return () => queueClearListeners.delete(listener);
}

function notifyQueueClears(): void {
  for (const listener of queueClearListeners) listener();
}

/** A refused prompt's JSON `message`, else its body text. */
function refusalText(body: string): string {
  try {
    const { message } = JSON.parse(body) as { message?: unknown };
    if (typeof message === "string" && message) return message.slice(0, 200);
  } catch {
    // A plain-text body.
  }
  return body.slice(0, 200);
}

function admissionOrder(sessionId: string): QueueAdmissionOrder {
  let order = queueAdmissionOrder.get(sessionId);
  if (!order) queueAdmissionOrder.set(sessionId, (order = { pending: new Set(), waiting: new Map() }));
  return order;
}

function forgetSettledOrder(sessionId: string, order: QueueAdmissionOrder): void {
  if (!order.clear && !order.pending.size) queueAdmissionOrder.delete(sessionId);
}

const CLEAR_UNCONFIRMED_MESSAGE = "Clear is unconfirmed. Your message was not sent.";

/** Resolves true when the task ran, false when an unconfirmed Clear refused it. */
function orderQueueAdmission(sessionId: string, task: (promptId: string) => Promise<void>): Promise<boolean> {
  const order = admissionOrder(sessionId);
  const promptId = newRandomId();
  const clear = order.clear;
  const run = clear
    ? clear.allowAdmission.then(async (allow) => {
        if (!allow) return false;
        await task(promptId);
        return true;
      })
    : task(promptId).then(() => true);
  order.pending.add(promptId);
  const settle = () => {
    if (order.pending.delete(promptId)) forgetSettledOrder(sessionId, order);
  };
  void run.then(settle, settle);
  return run;
}

// A replay timeout aborts the upload. The shorter composer deadline only releases the next send.
const UPLOAD_BYTES_PER_MS = 250;
const REPLAY_BYTES_PER_MS = 125;

// Ids of the rows this page held back and sends itself. A view can still show one as pending after it was sent.
const heldBackIds = new Set<string>();

/** Starts `send` once the session's earlier composer message is answered or out of time, showing a waiting row meanwhile. */
function orderPromptSend(
  sessionId: string,
  text: string,
  attachments: PromptAttachmentInput[] | undefined,
  send: (id: string, text: string, afterEarlier: boolean) => Promise<void>,
): Promise<boolean> {
  const order = admissionOrder(sessionId);
  const earlier = order.lastSend;
  let mustWait = earlier !== undefined;
  void earlier?.then(() => (mustWait = false));
  let finish!: () => void;
  const mine = new Promise<void>((resolve) => (finish = resolve));
  order.lastSend = mine;
  const done = () => {
    finish();
    if (order.lastSend === mine) order.lastSend = undefined;
  };
  const uploadBytes = (attachments ?? []).reduce((sum, a) => sum + a.dataB64.length, 0);
  const limitMs = WRITE_RECEIPT_DEADLINE_MS + Math.ceil(uploadBytes / UPLOAD_BYTES_PER_MS);
  const run = orderQueueAdmission(sessionId, async (id) => {
    let current = text;
    if (mustWait) {
      heldBackIds.add(id);
      order.waiting.set(id, text);
      dispatchQueueAction(sessionId, { kind: "enqueue_prompt", id, text, attachments });
      await earlier;
      const edited = order.waiting.get(id);
      if (edited === undefined) return;
      order.waiting.delete(id);
      flushSync(() => dispatchQueueAction(sessionId, { kind: "dequeue_prompt", id }));
      current = edited;
    }
    const sending = send(id, current, earlier !== undefined);
    void beforeDeadline(sending, limitMs).then(done, done);
    await sending;
  });
  void run.then(done, done);
  return run;
}

async function beforeDeadline<T>(task: Promise<T>, ms: number): Promise<T | undefined> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const deadline = new Promise<undefined>((resolve) => {
    timer = setTimeout(resolve, ms);
  });
  try {
    return await Promise.race([task, deadline]);
  } finally {
    clearTimeout(timer);
  }
}

// List other devices' rows after one deadline, then reconcile any rows drained during a slow replay.
async function waitForReplays(replays: Promise<void>, refresh: () => void): Promise<void> {
  const finished = await beforeDeadline(
    replays.then(() => true),
    WRITE_RECEIPT_DEADLINE_MS,
  );
  if (!finished) void replays.then(refresh);
}

function resumeDeferredPosts(
  sessionId: string,
  deferred: ReadonlySet<string>,
  refresh: () => void,
  skipped?: Set<string>,
): void {
  if (!deferred.size) return;
  const resumed = postQueuedInOrder(sessionId, async (entry) => {
    const rows = cacheGet(sessionId)?.queuedPrompts ?? [];
    for (const row of rows) {
      if (!row.pending || !deferred.has(row.id)) continue;
      const result = await postQueuedRow(sessionId, entry, row);
      // Another Clear can pause the row again before its replay starts.
      if (result === "deferred") skipped?.add(row.id);
      if (result === "post_failed") {
        dispatchQueueAction(sessionId, { kind: "error", message: QUEUE_POST_FAILED });
      }
    }
  });
  trackQueueWrite(sessionId, waitForReplays(resumed, refresh));
}

function startQueueClear(sessionId: string, visibleIds: readonly string[], refresh: () => void): void {
  if (!visibleIds.length) return;
  const order = admissionOrder(sessionId);
  if (order.clear) return;
  const ids = new Set(visibleIds);
  for (const id of ids) {
    if (order.waiting.delete(id)) dispatchQueueAction(sessionId, { kind: "dequeue_prompt", id });
  }
  const deferred = new Set<string>();
  let release!: (allow: boolean) => void;
  const allowAdmission = new Promise<boolean>((resolve) => (release = resolve));
  const finish = () => {
    bumpQueueMutations();
    order.clear = undefined;
    forgetSettledOrder(sessionId, order);
    release(true);
    notifyQueueClears();
  };
  const resume = () => {
    // Drop stale server rows before re-listing, but keep paused local drafts.
    flushSync(() => dispatchQueueAction(sessionId, { kind: "clear_queue", ids, keepPending: true }));
    finish();
  };
  const clear = { ids, deferred, state: "pending" as QueueClearState, allowAdmission, resume };
  order.clear = clear;
  bumpQueueMutations();
  notifyQueueClears();

  const pause = (state: "unconfirmed" | "resumable") => {
    order.clear = { ...clear, state };
    release(false);
    notifyQueueClears();
  };
  const refuse = (message: string) => {
    reportError(message);
    finish();
    resumeDeferredPosts(sessionId, deferred, refresh);
  };
  const run = async () => {
    const pending = (cacheGet(sessionId)?.queuedPrompts ?? []).filter((q) => q.pending && ids.has(q.id));
    const storedIds = pending.filter((q) => !q.attachments?.length).map((q) => q.id);
    const releasePause = storedIds.length ? persistQueueClearPause(sessionId, storedIds) : undefined;
    if (releasePause === null)
      return refuse("Could not clear queued messages. Browser storage could not save the change.");
    const localPause = new Set(pending.filter((q) => q.attachments?.length && !q.clearPending).map((q) => q.id));
    const deferLocal = (defer: boolean) => {
      if (localPause.size)
        flushSync(() => dispatchQueueAction(sessionId, { kind: "defer_queue_posts", ids: localPause, defer }));
    };
    deferLocal(true);
    const settle = (outcome: Awaited<ReturnType<typeof clearServerQueue>>) => {
      if (outcome === "unconfirmed") {
        pause("resumable");
      } else if (outcome === "accepted") {
        // The Daemon has retired these IDs even if an enqueue is still in transit.
        markQueuedRemoved(sessionId, ids);
        const posting = queuePosts.get(sessionId)?.posting;
        if (posting && ids.has(posting.id)) {
          posting.retired = true;
          posting.controller.abort();
        }
        flushSync(() => dispatchQueueAction(sessionId, { kind: "clear_queue", ids }));
        finish();
      } else {
        releasePause?.();
        deferLocal(false);
        refuse(
          outcome === "unsupported"
            ? "Could not clear queued messages. Upgrade or restart the Daemon, then refresh the dashboard."
            : "Could not clear queued messages. Try again.",
        );
      }
    };
    const deletion = clearServerQueue(sessionId, [...ids]);
    const result = await beforeDeadline(deletion, WRITE_RECEIPT_DEADLINE_MS);
    if (result !== undefined) return settle(result);
    pause("unconfirmed");
    void deletion.then(settle);
  };
  trackQueueWrite(sessionId, run());
}

// Send queue updates to mounted hooks or the stored Session state.
const queueAckTargets = new Map<string, Map<Dispatch<Action>, () => boolean>>();

export function pendingRowIds(state: AcpState): ReadonlySet<string> {
  return new Set(state.queuedPrompts.filter((q) => q.pending).map((q) => q.id));
}

/** True when a row became pending (enqueued) or stopped being pending (confirmed, removed, delivered). */
export function pendingRowsChanged(before: ReadonlySet<string>, state: AcpState): boolean {
  const now = pendingRowIds(state);
  return now.size !== before.size || [...now].some((id) => !before.has(id));
}

function dispatchQueueAction(sessionId: string, action: Action, commitBeforeList = false): void {
  const targets = queueAckTargets.get(sessionId);
  if (targets?.size) {
    for (const target of targets.keys()) {
      // A list started by this receipt must capture the confirmed queue, not its pre-commit identity.
      if (commitBeforeList || action.kind === "confirm_queued_prompt") flushSync(() => target(action));
      else target(action);
    }
    return;
  }
  const stored = cacheGet(sessionId);
  if (!stored) return;
  cacheSet(sessionId, reducer(stored, action));
  flushPersist(sessionId);
}

function showServerQueued(
  sessionId: string,
  id: string,
  text: string,
  attachments?: PromptAttachmentInput[],
  submissionId?: string,
): void {
  bumpQueueMutations();
  dispatchQueueAction(sessionId, { kind: "enqueue_prompt", id, text, attachments, submissionId });
  dispatchQueueAction(sessionId, { kind: "confirm_queued_prompt", id });
}

function postQueuedInOrder<T>(sessionId: string, task: (entry: QueuePosts) => Promise<T>): Promise<T> {
  const entry: QueuePosts = queuePosts.get(sessionId) ?? {
    tail: Promise.resolve(),
    posted: new Set<string>(),
    removed: new Set<string>(),
    taken: new Set<string>(),
    edited: new Map(),
  };
  const run = entry.tail.then(() => task(entry));
  entry.tail = run;
  queuePosts.set(sessionId, entry);
  const settle = () => {
    if (entry.tail !== run) return;
    queuePosts.delete(sessionId);
  };
  run.then(settle, settle);
  return run;
}

// Ids of the rows whose last enqueue got no usable answer.
const failedPostIds = new Set<string>();

/** "unresolved": it was removed while its POST was out, and nothing says yet whether it will still be sent. */
type QueuePostResult =
  | "confirmed"
  | "post_failed"
  | "edit_failed"
  | "deferred"
  | "cleared"
  | "unresolved"
  | "delivery_unknown";

function canReplayQueue(sessionId: string): boolean {
  const targets = queueAckTargets.get(sessionId);
  if (!targets) return false;
  for (const allowed of targets.values()) {
    if (allowed()) return true;
  }
  return false;
}

async function postQueuedRow(
  sessionId: string,
  entry: QueuePosts,
  row: Parameters<typeof enqueueServerPrompt>[1] & { pendingEdit?: boolean },
  fresh = false,
): Promise<QueuePostResult> {
  if (entry.posted.has(row.id)) return "confirmed";
  if (entry.removed.has(row.id)) return "cleared";
  const clearing = queueAdmissionOrder.get(sessionId)?.clear;
  if (clearing?.ids.has(row.id)) {
    clearing.deferred.add(row.id);
    return "deferred";
  }
  if (cacheGet(sessionId)?.queuedPrompts.some((q) => q.id === row.id && q.clearPending)) return "deferred";
  // A fresh fallback reuses the ID just retired from the waiting strip.
  if (!fresh && (!canReplayQueue(sessionId) || isQueuedReplayBlocked(sessionId, row.id))) return "deferred";
  const sent = entry.edited.get(row.id)?.text ?? row.text;
  const controller = new AbortController();
  const posting: NonNullable<QueuePosts["posting"]> = { id: row.id, controller };
  entry.posting = posting;
  const bytes = row.attachments?.reduce((n, a) => n + a.dataB64.length, 0) ?? 0;
  const timer = fresh
    ? undefined
    : setTimeout(() => controller.abort(), WRITE_RECEIPT_DEADLINE_MS + Math.ceil(bytes / REPLAY_BYTES_PER_MS));
  const saved = await enqueueServerPrompt(sessionId, { ...row, text: sent }, controller.signal);
  clearTimeout(timer);
  entry.posting = undefined;
  // A removal can reach the server before the POST.
  const removeLate = async (posted: boolean): Promise<QueuePostResult> => {
    if (entry.taken.has(row.id)) return "cleared";
    let onUnsure!: () => void;
    const unsure = new Promise<undefined>((resolve) => (onUnsure = () => resolve(undefined)));
    const settled = removeAfterPost(sessionId, row.id, onUnsure);
    holdEditsDuring(sessionId, row.id, Promise.race([settled, unsure]));
    const drop = () => {
      // The removal that came first may have failed and put the row back.
      bumpQueueMutations();
      dispatchQueueAction(sessionId, { kind: "dequeue_prompt", id: row.id });
    };
    const answer = await Promise.race([beforeDeadline(settled, REMOVAL_AFTER_POST_WAIT_MS), unsure]);
    if (entry.taken.has(row.id)) return "cleared";
    if (answer === undefined) {
      // The removal goes on, and the sends behind this one no longer wait for it.
      void settled.then((late) => {
        if (late !== "removed") return;
        drop();
      });
      return "unresolved";
    }
    if (answer === "removed") {
      drop();
      return "cleared";
    }
    if (answer === "gone") return "confirmed";
    // A POST that landed left its row queued when the removal failed, unless an earlier one may still take it. Of a
    // POST without an answer nothing is known.
    const open = answer === "unknown" || !!queueRemovalHolds.get(sessionId)?.has(row.id);
    return posted && !open ? "confirmed" : "unresolved";
  };
  if (saved === "refused" || saved === "unconfirmed") {
    if (entry.removed.has(row.id)) return posting.retired ? "cleared" : removeLate(false);
    failedPostIds.add(row.id);
    return "post_failed";
  }
  failedPostIds.delete(row.id);
  entry.posted.add(row.id);
  if ("delivered" in saved || "cleared" in saved || "delivery_unknown" in saved) {
    bumpQueueMutations();
    dispatchQueueAction(sessionId, { kind: "dequeue_prompt", id: row.id });
    if ("delivery_unknown" in saved) {
      if (entry.taken.has(row.id) || posting.retired) return "cleared";
      if (fresh) {
        dispatchQueueAction(sessionId, {
          kind: "mark_prompt_unconfirmed",
          id: row.id,
          text: sent,
          attachments: attachmentPreviews(row.attachments),
          reason: "The Daemon could not confirm delivery",
          message: DELIVERY_UNKNOWN_MESSAGE,
        });
        reportSendFailure(sessionId, false);
      } else {
        dispatchQueueAction(sessionId, { kind: "error", message: DELIVERY_UNKNOWN_MESSAGE });
      }
      return "delivery_unknown";
    }
    // A cleared receipt is a removal, not a delivery: no turn follows it.
    return "cleared" in saved ? "cleared" : "confirmed";
  }
  if (entry.removed.has(row.id)) return removeLate(true);
  // A replay can return a row committed before the local edit.
  let storedText = "text" in saved ? saved.text : sent;
  let latest = entry.edited.get(row.id)?.text ?? (row.pendingEdit ? row.text : undefined);
  while (latest !== undefined && latest !== storedText) {
    const write = editServerQueuedPrompt(sessionId, row.id, latest);
    trackQueueWrite(sessionId, write);
    const result = await write;
    if (result === "gone") {
      dispatchQueueAction(sessionId, { kind: "dequeue_prompt", id: row.id });
      return "confirmed";
    }
    const next = entry.edited.get(row.id)?.text;
    if (result !== "saved" && (next === undefined || next === latest)) {
      dispatchQueueAction(sessionId, { kind: "confirm_queued_prompt", id: row.id, text: latest });
      dispatchQueueAction(sessionId, {
        kind: "error",
        message: result === "failed" ? QUEUE_EDIT_FAILED : result.conflict,
      });
      return "edit_failed";
    }
    if (result === "saved") storedText = latest;
    latest = next;
  }
  entry.edited.get(row.id)?.confirm();
  bumpQueueMutations();
  dispatchQueueAction(sessionId, { kind: "confirm_queued_prompt", id: row.id });
  return "confirmed";
}

function migrateQueue(sessionId: string, pending: QueuedPrompt[], skipped: Set<string>): Promise<void> {
  const waiting = queueAdmissionOrder.get(sessionId)?.waiting;
  for (const { id } of pending) {
    if (heldBackIds.has(id) && !waiting?.has(id)) dispatchQueueAction(sessionId, { kind: "dequeue_prompt", id });
  }
  const rows = pending.filter((q) => !heldBackIds.has(q.id));
  if (rows.length === 0) return Promise.resolve();
  return postQueuedInOrder(sessionId, async (entry) => {
    for (const q of rows) {
      if ((await postQueuedRow(sessionId, entry, q)) === "deferred") skipped.add(q.id);
    }
  });
}

/** Ids of the pending queue rows the transcript shows as sent: the reply to their enqueue is late or lost. */
function pendingIdsShownSent(state: AcpState): string[] {
  const pending = state.queuedPrompts.filter((q) => q.pending);
  if (!pending.length) return [];
  const sent = new Set(
    state.activity.flatMap((r) => (r.kind === "user_prompt" ? [r.id, ...(r.mergedPromptIds ?? [])] : [])),
  );
  return pending.filter((q) => sent.has(q.id)).map((q) => q.id);
}

/**
 * Asks the Daemon about `ids` again, after any enqueue still in flight. The transcript alone can't retire a row: a
 * prompt whose worker was lost is shown there too, and is queued again under the same id.
 */
function recheckPendingRows(
  sessionId: string,
  ids: ReadonlySet<string>,
  skipped: Set<string>,
  refresh: () => void,
): void {
  void postQueuedInOrder(sessionId, async (entry) => {
    for (const row of cacheGet(sessionId)?.queuedPrompts ?? []) {
      if (!row.pending || !ids.has(row.id)) continue;
      const result = await postQueuedRow(sessionId, entry, row);
      if (result === "deferred") skipped.add(row.id);
      if (result === "deferred" || result === "post_failed") continue;
      const failed = cacheGet(sessionId)?.queuedPrompts.some((q) => q.pending && failedPostIds.has(q.id));
      if (!failed) dispatchQueueAction(sessionId, { kind: "clear_error", message: QUEUE_POST_FAILED });
      // The Daemon may still hold a row whose delivery it could not confirm.
      refresh();
    }
  });
}

function enqueueServer(
  sessionId: string,
  id: string,
  text: string,
  attachments?: PromptAttachmentInput[],
): Promise<QueuePostResult> {
  const row = { id, text, attachments };
  dispatchQueueAction(sessionId, { kind: "enqueue_prompt", ...row });
  reportAcpInteraction("prompt_queued");
  return postQueuedInOrder(sessionId, async (entry) => {
    const result = await postQueuedRow(sessionId, entry, row, true);
    if (result === "post_failed") dispatchQueueAction(sessionId, { kind: "error", message: QUEUE_POST_FAILED });
    return result;
  });
}

// The ids stay marked when a removal fails: a POST that lands later must not queue the row again.
function markQueuedRemoved(sessionId: string, ids: Iterable<string>): void {
  const clearing = queueAdmissionOrder.get(sessionId)?.clear;
  const entry = queuePosts.get(sessionId);
  for (const id of ids) {
    clearing?.deferred.delete(id);
    entry?.removed.add(id);
  }
}

async function markQueuedEdited(sessionId: string, id: string, text: string): Promise<boolean> {
  const entry = queuePosts.get(sessionId);
  if (!entry) return false;
  // An edit of a row that came back after its removal failed means it is wanted again.
  entry.removed.delete(id);
  return new Promise<boolean>((resolve) => {
    entry.edited.set(id, { text, confirm: () => resolve(true) });
    // A failed or skipped POST can finish without confirming the edit.
    const unconfirmed = () => resolve(false);
    void entry.tail.then(unconfirmed, unconfirmed);
  });
}

// Tracks optimistic queue changes and acknowledged admissions.
// One monotonic counter, not per session: another session's bump only costs a spare re-list.
let queueMutations = 0;

function bumpQueueMutations(): void {
  queueMutations += 1;
}

// Queue lists await their Session's writes. Explicit edits also record which row is saving.
const queueWrites = new Map<string, Map<Promise<unknown>, string | undefined>>();

function trackQueueWrite(sessionId: string, write: Promise<unknown>, editId?: string): void {
  const tracked: Promise<unknown> = write.finally(() => {
    const writes = queueWrites.get(sessionId);
    writes?.delete(tracked);
    if (!writes?.size) queueWrites.delete(sessionId);
    bumpQueueMutations();
  });
  let writes = queueWrites.get(sessionId);
  if (!writes) queueWrites.set(sessionId, (writes = new Map()));
  writes.set(tracked, editId);
}

// Rows whose DELETE is unanswered: an edit saved now could be removed with the row. Unlike
// queueWrites, list hydration does not wait for these, since an answer may never come.
const queueRemovalHolds = new Map<string, Map<string, number>>();

function holdEditsDuring(sessionId: string, id: string, removal: Promise<unknown>): void {
  let holds = queueRemovalHolds.get(sessionId);
  if (!holds) queueRemovalHolds.set(sessionId, (holds = new Map()));
  const rows = holds;
  rows.set(id, (rows.get(id) ?? 0) + 1);
  dispatchQueueAction(sessionId, { kind: "removal_unresolved", id, unresolved: true });
  const release = () => {
    const left = (rows.get(id) ?? 1) - 1;
    if (left > 0) return void rows.set(id, left);
    rows.delete(id);
    if (!rows.size) queueRemovalHolds.delete(sessionId);
    dispatchQueueAction(sessionId, { kind: "removal_unresolved", id, unresolved: false });
  };
  void removal.then(release, release);
}

type RemovalAnswer = Awaited<ReturnType<typeof removeServerQueuedPrompt>>;

const tookRow = (answer: string): answer is "removed" | "gone" => answer === "removed" || answer === "gone";

/**
 * Asks until the Daemon says what became of the row, then none of `removals` can change it, or
 * until `stop` or a refusal. Each request ends at its deadline, so only one is open at a time.
 */
async function withdrawRemovals(
  sessionId: string,
  id: string,
  removals: readonly string[],
  stop: AbortSignal,
  onNoRoute?: () => void,
): Promise<{ queued: boolean; cleared: boolean } | undefined> {
  for (let attempt = 0; !stop.aborted; attempt++) {
    const request = new AbortController();
    const cancel = () => request.abort();
    stop.addEventListener("abort", cancel);
    const asked = keepServerQueuedPrompt(sessionId, id, removals, request.signal);
    const kept = await beforeDeadline(asked, WRITE_RECEIPT_DEADLINE_MS);
    cancel();
    stop.removeEventListener("abort", cancel);
    if (kept === "refused") return undefined;
    if (kept === "no_route") onNoRoute?.();
    else if (kept && kept !== "failed") return kept;
    const wait = QUEUE_LIST_RETRY_MS[Math.min(attempt, QUEUE_LIST_RETRY_MS.length - 1)];
    await new Promise((resolve) => setTimeout(resolve, wait));
  }
  return undefined;
}

/** How long the sends behind a late POST wait for its removal: one try, and most of a second. */
const REMOVAL_AFTER_POST_WAIT_MS = 2 * WRITE_RECEIPT_DEADLINE_MS;

/**
 * The removal the user asked for while the POST was out. It is never withdrawn: one that got no
 * answer may still run, and without it the row would be delivered. It is sent again under the same token,
 * which repeats the answer of one that ran, until one takes the row or all have failed with an answer. After a
 * refusal none is sent; without an answer to the ones before it, that settles nothing. The first stays open for a
 * late answer; each later one ends when the next is sent. "gone": the row was delivered. "unknown": it is not
 * queued, and the Daemon refuses to say why. `onUnsure`: it is not queued, and the Daemon may have no keep to say why.
 */
async function removeAfterPost(
  sessionId: string,
  id: string,
  onUnsure: () => void,
): Promise<RemovalAnswer | "unknown"> {
  const removal = newRandomId();
  const requests: Promise<RemovalAnswer>[] = [];
  let open = 0;
  let unanswered = false;
  let refused = false;
  let settle!: (answer: RemovalAnswer) => void;
  const settled = new Promise<RemovalAnswer>((resolve) => (settle = resolve));
  const send = async (signal?: AbortSignal) => {
    open += 1;
    const request = removeServerQueuedPrompt(sessionId, id, removal, signal);
    requests.push(request);
    const answer = await request;
    open -= 1;
    unanswered ||= answer === "unanswered";
    refused ||= answer === "refused";
    // One without an answer may still run, so the others failing settles nothing.
    if (tookRow(answer) || (open === 0 && !unanswered)) settle(answer);
  };
  let last: AbortController | undefined;
  for (let attempt = 0; ; attempt++) {
    const next = attempt > 0 ? new AbortController() : undefined;
    const sent = send(next?.signal);
    last?.abort();
    last = next;
    const wait = QUEUE_LIST_RETRY_MS[Math.min(attempt, QUEUE_LIST_RETRY_MS.length - 1)]!;
    await beforeDeadline(Promise.race([settled, sent]), WRITE_RECEIPT_DEADLINE_MS);
    const answer = (await beforeDeadline(settled, wait)) ?? (refused ? await settled : undefined);
    if (answer === undefined) continue;
    last?.abort();
    if (answer !== "gone") return answer;
    // Delivered, or removed by an earlier DELETE or another tab: keep knows. The row is not queued, so nothing is withdrawn.
    const first = requests[0]!;
    const stop = new AbortController();
    const taken = new Promise<"removed">((resolve) => void first.then((it) => it === "removed" && resolve(it)));
    const kept = withdrawRemovals(sessionId, id, [removal], stop.signal, () => {
      void beforeDeadline(first, WRITE_RECEIPT_DEADLINE_MS).then((it) => it !== "removed" && onUnsure());
    });
    const told = kept.then((it) => it ?? beforeDeadline(first, WRITE_RECEIPT_DEADLINE_MS).then(() => undefined));
    const row = await Promise.race([taken, told]);
    stop.abort();
    if (row === "removed") return row;
    return !row || row.queued ? "unknown" : row.cleared ? "removed" : "gone";
  }
}

/**
 * Settles unanswered DELETEs by their own late answers or by keep, whichever is definite first.
 * "failed": all failed or were refused, so none can still run. One that ended without an answer may, and of a
 * withdrawn one's row nothing is known; only keep can say.
 */
async function settleUnanswered(
  sessionId: string,
  id: string,
  removals: readonly string[],
  requests: readonly Promise<RemovalAnswer>[],
): Promise<"removed" | "gone" | "kept" | "failed"> {
  const stop = new AbortController();
  const never = new Promise<never>(() => {});
  const answered = requests.map((request) => request.then((answer) => (tookRow(answer) ? answer : never)));
  const all = Promise.all(requests).then((answers) =>
    answers.every((answer) => answer === "failed" || answer === "refused") ? "failed" : never,
  );
  const kept = withdrawRemovals(sessionId, id, removals, stop.signal).then((row) => {
    if (!row) return never;
    return row.queued ? "kept" : row.cleared ? "removed" : "gone";
  });
  try {
    return await Promise.race([kept, all, ...answered]);
  } finally {
    stop.abort();
  }
}

/** Waits before re-listing after a failed queue list; then the next poll change or turn retries. */
const QUEUE_LIST_RETRY_MS = [2000, 5000, 15000];

export function useAcpSession(
  sessionId: string | null,
  /** Explicit worker shutdown also disables queue delivery while it is in progress. */
  workerState: "absent" | "resuming" | "running" | "stopping" = "running",
  archivedAt: string | null = null,
  snoozedUntil: string | null = null,
  /** The session list's `queued_count`; a change means another client may have changed the queue. */
  polledQueuedCount?: number,
  sessionStopped?: boolean,
  sessionRuntimeEpoch?: string | null,
  sessionStopAttempt?: SessionStopAttempt,
  sessionGeneration?: number,
  sessionCursor?: RuntimeCursor,
) {
  sweepExpiredStorage();
  const [state, dispatch] = useReducer(reducer, sessionId, initialState);
  useRetryStop(
    sessionId,
    sessionStopped,
    state,
    dispatch,
    sessionRuntimeEpoch,
    sessionStopAttempt,
    sessionGeneration,
    sessionCursor,
  );
  const queueClear = useSyncExternalStore(
    subscribeQueueClears,
    () => (sessionId === null ? null : (queueAdmissionOrder.get(sessionId)?.clear ?? null)),
    () => null,
  );
  const queueClearState = queueClear?.state ?? null;
  const visibleQueue = useMemo(() => {
    const rows = queueClear
      ? state.queuedPrompts.filter((q) => q.held || !queueClear.ids.has(q.id))
      : state.queuedPrompts;
    const visible = sessionId ? withQueueClearPauses(sessionId, rows) : rows;
    const waiting = sessionId ? queueAdmissionOrder.get(sessionId)?.waiting : undefined;
    if (!waiting?.size) return visible;
    return visible.map((q) => (waiting.has(q.id) ? { ...q, waiting: true } : q));
  }, [sessionId, queueClear, state.queuedPrompts]);
  const visibleState = useMemo(
    () => (visibleQueue === state.queuedPrompts ? state : { ...state, queuedPrompts: visibleQueue }),
    [visibleQueue, state],
  );
  const [queueRefresh, refreshQueue] = useReducer((revision: number) => revision + 1, 0);
  const archivedAtRef = useLatestRef(archivedAt);
  const snoozedUntilRef = useLatestRef(snoozedUntil);
  const sessionIdRef = useLatestRef(sessionId);
  const unconfirmedRef = useRef<ReadonlySet<string>>(new Set());
  useEffect(() => {
    if (!sessionIdRef.current) return;
    cacheSet(sessionIdRef.current, state);
    // An unconfirmed row is the only retry copy, and a confirmed one must not be re-sent by another window, so persist both now.
    if (pendingRowsChanged(unconfirmedRef.current, state)) flushPersist(sessionIdRef.current);
    unconfirmedRef.current = pendingRowIds(state);
  }, [state, sessionIdRef]);
  // Separate from the `[state]` effect: its cleanup runs on every state change and would defeat the throttle.
  useEffect(
    () => () => {
      // Cleanup on session switch or unmount.
      // eslint-disable-next-line react-you-might-not-need-an-effect/no-event-handler
      if (sessionId) flushPersist(sessionId);
    },
    [sessionId],
  );
  const queuedPromptsRef = useLatestRef(state.queuedPrompts);
  const connection = useAcpConnection(sessionId, sessionIdRef, state, dispatch);
  const { status, lastActivityRef } = connection;
  const inputStateRef = useRef(state);
  const connectionStatusRef = useRef(status);
  useLayoutEffect(() => {
    inputStateRef.current = state;
    connectionStatusRef.current = status;
  }, [state, status]);
  const actionOwner = useMemo(() => Symbol(sessionId ?? undefined), [sessionId]);
  const requireNativeInput = useCallback(
    (
      target?: NonNullable<AcpState["interactionError"]>["target"],
      mode: "native" | "decision" | "prompt_intent" | "authorized_snooze_wake" = "native",
    ): boolean => {
      const current = inputStateRef.current;
      const allowed =
        mode === "decision"
          ? !!target && !archivedAtRef.current && canDecideRequest(current, target.nonce)
          : mode === "native"
            ? nativeInputAvailable(current)
            : mode === "prompt_intent"
              ? canSubmitPromptIntent(current)
              : current.nativeSnapshotSeq != null && current.connectionUnavailable === null;
      if (connectionStatusRef.current === "open" && allowed) return true;
      dispatch({ kind: "error", message: NATIVE_INPUT_UNCONFIRMED, target });
      return false;
    },
    [inputStateRef, connectionStatusRef, archivedAtRef],
  );

  // Reject failures so the card rolls back and the same nonce remains retryable.

  const resolveApproval = useCallback(
    async (nonce: string, decision: ApprovalDecision, optionId?: string) => {
      if (!sessionId) return;
      if (!requireNativeInput({ kind: "approval", nonce }, "decision")) throw new Error(NATIVE_INPUT_UNCONFIRMED);
      let res: Response;
      try {
        res = await fetch(
          acpUrl(sessionId, `approvals/${encodeURIComponent(nonce)}`),
          jsonPost(optionId === undefined ? { decision } : { decision, option_id: optionId }),
        );
      } catch (e) {
        dispatch({
          kind: "error",
          message: `Network error resolving approval: ${describeError(e)}`,
          target: { kind: "approval", nonce },
        });
        throw e;
      }
      const detail = res.ok ? "" : await safeText(res);
      const outcome = classifyResolveResponse("approval", res.ok, res.status, detail, nonce);
      if (outcome.kind === "resolved") {
        dispatch({ kind: "approval_resolved_locally", nonce });
        return;
      }
      dispatch({ kind: "error", message: outcome.message, target: { kind: "approval", nonce } });
      throw new Error(outcome.message);
    },
    [sessionId, requireNativeInput],
  );

  const resolveElicitation = useCallback(
    async (nonce: string, resolution: ElicitationResolution) => {
      if (!sessionId) return;
      if (!requireNativeInput({ kind: "elicitation", nonce }, "decision")) throw new Error(NATIVE_INPUT_UNCONFIRMED);
      const callback = resolution.action === "open_callback";
      let res: Response;
      try {
        const request = jsonPost(resolution);
        res = await fetch(
          acpUrl(sessionId, `elicitations/${encodeURIComponent(nonce)}`),
          callback ? { ...request, redirect: "error" } : request,
        );
      } catch (e) {
        const message = callback
          ? "The address was not confirmed. The question is still open. Check your dashboard sign-in and connection, then try again."
          : `Network error resolving question: ${describeError(e)}`;
        dispatch({ kind: "error", message, target: { kind: "elicitation", nonce } });
        throw callback ? new Error(message) : e;
      }
      const detail = res.ok ? "" : await safeText(res);
      const confirmed = callback ? res.status === 204 && !res.redirected : res.ok;
      const code = res.headers.get("AoE-Error-Code") ?? "";
      const callbackGone = res.status === 404 && code === "pending_target_gone" && !res.redirected;
      const outcome =
        callback && !confirmed && !callbackGone
          ? { kind: "error" as const, message: "The server did not confirm delivery." }
          : classifyResolveResponse("elicitation", confirmed || (callback && callbackGone), res.status, detail, nonce);
      const callbackBusy = res.status === 409 && code === "elicitation_callback_busy";
      if (outcome.kind === "error" && (callback || callbackBusy)) {
        const statuses: Record<string, number> = {
          elicitation_callback_invalid: 422,
          elicitation_callback_refused: 403,
          elicitation_callback_failed: 502,
          elicitation_callback_busy: 409,
        };
        outcome.message = callbackBusy
          ? "The sign-in address is being sent. The question is still open. Wait for it to finish, then try again."
          : "The server did not confirm delivery. The question is still open. Check your dashboard sign-in and connection, then try again.";
        if (res.status === 400 || (res.status === 422 && !code)) {
          outcome.message =
            "The server refused this sign-in address. The question is still open. Check that the dashboard and Daemon are up to date, then try again.";
        } else if (res.status === 403 && code === "elevation_required") {
          outcome.message = "Confirm your passphrase, then send the address again.";
        } else if (res.status === 403 && (code === "cityhall_mode" || code === "read_only")) {
          outcome.message =
            "This dashboard cannot forward sign-in addresses. Open the link on the agent's machine instead.";
        } else if (statuses[code] === res.status) {
          try {
            const body = JSON.parse(detail) as { message?: unknown };
            if (typeof body.message === "string" && body.message.trim()) outcome.message = body.message;
          } catch {
            // A proxy may have replaced the Daemon's body; keep the address for another try.
          }
        }
      }
      if (outcome.kind === "resolved") {
        dispatch({ kind: "elicitation_resolved_locally", nonce, resolution });
        return;
      }
      dispatch({ kind: "error", message: outcome.message, target: { kind: "elicitation", nonce } });
      throw callbackBusy ? new ElicitationBusyError(outcome.message) : new Error(outcome.message);
    },
    [sessionId, requireNativeInput],
  );

  // POST a prompt behind an optimistic overlay row keyed by its prompt_id and report the outcome.
  const dispatchPromptNow = useCallback(
    async (
      promptId: string,
      text: string,
      attachments?: PromptAttachmentInput[],
      queuedPromptId?: string,
      afterEarlier = false,
      authorizedSnoozeWake = false,
      recoveryExpected?: string,
    ): Promise<PromptSendResult> => {
      if (!sessionId) return { kind: "retryable_failure", message: null, reason: "" };
      const previews = attachmentPreviews(attachments);
      dispatchQueueAction(sessionId, {
        kind: "user_prompt",
        id: promptId,
        text,
        attachments: previews.length > 0 ? previews : undefined,
        keepErrors: afterEarlier,
      });
      if (
        !requireNativeInput(
          undefined,
          recoveryExpected !== undefined ? "native" : authorizedSnoozeWake ? "authorized_snooze_wake" : "prompt_intent",
        )
      ) {
        dispatchQueueAction(sessionId, { kind: "prompt_send_rejected", id: promptId });
        dispatchQueueAction(sessionId, { kind: "prompt_answered", promptId });
        return { kind: "non_retryable_failure", message: NATIVE_INPUT_UNCONFIRMED, reason: NATIVE_INPUT_UNCONFIRMED };
      }
      lastActivityRef.current = Date.now();
      try {
        const request = jsonPost(
          {
            text,
            prompt_id: promptId,
            ...(recoveryExpected !== undefined ? { no_revive: true, recovery_expected: recoveryExpected } : {}),
            ...(queuedPromptId ? { queued_prompt_id: queuedPromptId } : {}),
            attachments: (attachments ?? []).map((a) => ({
              kind: a.kind,
              mime_type: a.mimeType,
              data: a.dataB64,
              name: a.name,
            })),
          },
          PROMPT_ORIGIN_HEADERS,
        );
        const url = acpUrl(sessionId, "prompt");
        // A transport failure can come after admission. Retry the same submission once.
        let retried = false;
        const res = await fetch(url, request).catch((error: unknown) => {
          if (recoveryExpected !== undefined) throw error;
          retried = true;
          return fetch(url, request);
        });
        if (!res.ok) {
          const body = await safeText(res, Infinity);
          const detail = body.slice(0, 200);
          if (res.status === 409 && detail.startsWith("queued_prompt_gone")) {
            dispatchQueueAction(sessionId, { kind: "rollback_optimistic_prompt", id: promptId });
            return { kind: "queued_gone" };
          }
          const kept = keptPrompt(res.status, body);
          if (kept) {
            // The queue cannot advance until the login: say what to run.
            if (kept.message) {
              dispatchQueueAction(sessionId, {
                kind: "blocked_launch",
                message: kept.message,
                cause: kept.cause,
                promptId,
              });
            }
            return { kind: "queued", queuedId: kept.queuedId, submissionId: promptId };
          }
          // A retry's 4xx (a revoked device's 401, say) can't say whether the first attempt ran.
          const rejected = res.status >= 400 && res.status < 500 && !retried;
          // The worker is not up yet (idle-stopped or parked): the caller re-queues it, so no banner.
          const workerNotReady = res.status === 503 && detail.startsWith("worker_not_ready");
          const settle = rejected
            ? "prompt_send_rejected"
            : workerNotReady
              ? "rollback_optimistic_prompt"
              : "settle_inflight_prompt";
          dispatchQueueAction(sessionId, { kind: settle, id: promptId });
          if (workerNotReady) return { kind: "worker_not_ready" };
          const shown = refusalText(body);
          const failure = `Could not send prompt (${res.status}). ${shown}`.trim();
          reportSendFailure(sessionId, rejected);
          const said = shown.trim() ? `: ${shown.trim()}` : "";
          return rejected
            ? { kind: "non_retryable_failure", message: failure, reason: `Refused (${res.status})${said}` }
            : { kind: "retryable_failure", message: failure, reason: `Error ${res.status}${said}` };
        }
        let body: PromptDispatchBody = {};
        try {
          body = ((await res.json()) as PromptDispatchBody | null) ?? {};
        } catch {
          // No body means it was dispatched.
        }
        if (body.disposition === "queued") {
          return { kind: "queued", queuedId: body.queued_id ?? promptId, submissionId: promptId };
        }
        if (body.disposition === "replayed") {
          if (body.outcome === "queued") {
            refreshQueue();
            return { kind: "queued", queuedId: promptId, submissionId: promptId };
          }
          if (body.outcome === "delivery_unknown") {
            refreshQueue();
            reportSendFailure(sessionId, false);
            return {
              kind: "unconfirmed",
              message: DELIVERY_UNKNOWN_MESSAGE,
              reason: "The Daemon could not confirm delivery",
            };
          }
          dispatchQueueAction(sessionId, { kind: "rollback_optimistic_prompt", id: promptId });
          if (body.outcome === "cleared") {
            // The recorded receipt says the row was removed, so no turn follows.
            refreshQueue();
            return { kind: "cleared" };
          }
          dispatchQueueAction(sessionId, { kind: "dequeue_prompt", id: promptId });
        }
        return { kind: "dispatched" };
      } catch (e) {
        // Settling is the safe direction: a false idle converges on the next frame, a false active never does.
        dispatchQueueAction(sessionId, { kind: "settle_inflight_prompt", id: promptId });
        reportSendFailure(sessionId, false);
        const message = `Network error sending prompt: ${describeError(e)}`;
        return { kind: "retryable_failure", message, reason: "No answer from the Daemon" };
      } finally {
        dispatchQueueAction(sessionId, { kind: "prompt_answered", promptId });
      }
    },
    [sessionId, lastActivityRef, requireNativeInput],
  );

  // Reports what the submission did, including the prompt id the daemon files the row under, so
  // AcpRuntime can restore or label an unsent prompt's row; refused when nothing was submitted,
  // with the sender's reason when there is one.
  const sendPrompt = useCallback(
    async (text: string, attachments?: PromptAttachmentInput[]): Promise<PromptSendOutcome> => {
      if (!sessionId) return { kind: "refused", message: null };
      // An archived session never starts on a prompt; the daemon refuses it too.
      if (archivedAtRef.current) {
        const message = "session is archived; unarchive it first";
        return { kind: "unsent", text, attachments, rowId: null, message, reason: "This session is archived" };
      }
      if (!requireNativeInput(undefined, "prompt_intent")) {
        return {
          kind: "unsent",
          text,
          attachments,
          rowId: null,
          message: NATIVE_INPUT_UNCONFIRMED,
          reason: NATIVE_INPUT_UNCONFIRMED,
        };
      }
      // Set by the callback below, so a send that never reaches it stays refused.
      let outcome: PromptSendOutcome = { kind: "refused", message: null };
      const admitted = await orderPromptSend(sessionId, text, attachments, async (promptId, sent, afterEarlier) => {
        const edited = sent === text ? undefined : sent;
        const authorizedSnoozeWake = !!snoozedUntilRef.current && inputStateRef.current.promptWakeEligible;
        if (snoozedUntilRef.current && !requireNativeInput(undefined, "prompt_intent")) {
          outcome = {
            kind: "unsent",
            text: sent,
            attachments,
            rowId: null,
            message: NATIVE_INPUT_UNCONFIRMED,
            reason: NATIVE_INPUT_UNCONFIRMED,
          };
          return;
        }
        // The reconciler skips snoozed sessions, so wake them before sending.
        if (snoozedUntilRef.current && !(await setSessionSnooze(sessionId, null))) {
          const message = "Could not wake this session. Please retry, or unsnooze from the sidebar.";
          outcome = {
            kind: "unsent",
            text: sent,
            attachments,
            rowId: null,
            message,
            reason: "Could not wake this session",
          };
          return;
        }
        const result = await dispatchPromptNow(
          promptId,
          sent,
          attachments,
          undefined,
          afterEarlier,
          authorizedSnoozeWake,
        );
        if (result.kind === "non_retryable_failure") {
          outcome = {
            kind: "unsent",
            text: sent,
            attachments,
            rowId: promptId,
            message: result.message,
            reason: result.reason,
          };
          return;
        }
        if (result.kind === "retryable_failure" || result.kind === "unconfirmed") {
          dispatchQueueAction(sessionId, {
            kind: "mark_prompt_unconfirmed",
            id: promptId,
            text: sent,
            attachments: attachmentPreviews(attachments),
            reason: result.reason,
            message: result.kind === "unconfirmed" ? (result.message ?? undefined) : undefined,
          });
          outcome = { kind: "uncertain", rowId: promptId, message: result.message };
          return;
        }
        if (result.kind === "queued") {
          showServerQueued(sessionId, result.queuedId, sent, attachments, result.submissionId);
          reportAcpInteraction("prompt_queued");
          // The daemon parked it under this row id, which is the id it delivers under.
          outcome = { kind: "accepted", promptId: result.queuedId, queued: true, edited };
          return;
        }
        if (result.kind === "worker_not_ready") {
          heldBackIds.delete(promptId);
          const queued = await enqueueServer(sessionId, promptId, sent, attachments);
          if (queued === "edit_failed") refreshQueue();
          // A refused queue POST leaves the retry row and its banner, and nothing to follow.
          if (queued === "post_failed") {
            outcome = { kind: "refused", message: "Couldn't queue your message on the server; it may not send." };
            return;
          }
          if (queued === "cleared") {
            outcome = { kind: "refused", message: "This message was removed before it was sent." };
            return;
          }
          if (queued === "delivery_unknown") {
            refreshQueue();
            outcome = { kind: "uncertain", rowId: promptId, message: DELIVERY_UNKNOWN_MESSAGE };
            return;
          }
          if (queued === "unresolved") {
            const message = "Could not confirm that this message was removed. It may still be sent.";
            outcome = { kind: "uncertain", rowId: promptId, message };
            return;
          }
          outcome = { kind: "accepted", promptId, queued: true, edited };
          return;
        }
        if (result.kind === "queued_gone") {
          outcome = { kind: "refused", message: "That queued message was already delivered or removed." };
          return;
        }
        if (result.kind === "cleared") {
          outcome = { kind: "refused", message: "This message was removed before it was sent." };
          return;
        }
        outcome = { kind: "accepted", promptId, queued: false, edited };
      });
      if (!admitted) {
        return {
          kind: "unsent",
          text,
          attachments,
          rowId: null,
          message: CLEAR_UNCONFIRMED_MESSAGE,
          reason: "Clear is unconfirmed",
        };
      }
      return outcome;
    },
    [sessionId, archivedAtRef, snoozedUntilRef, dispatchPromptNow, requireNativeInput],
  );

  const retryOperationInFlightRef = useRef(false);
  const retryOperation = useCallback(
    async (
      text: string,
      attachments: PromptAttachmentInput[] | undefined,
      observeExpected: string,
    ): Promise<boolean> => {
      if (!sessionId || retryOperationInFlightRef.current) return false;
      const current = inputStateRef.current;
      if (
        connectionStatusRef.current !== "open" ||
        !nativeInputAvailable(current) ||
        !observeExpected ||
        current.recovery?.observe_expected !== observeExpected ||
        !current.recovery.actions.retry_operation
      ) {
        dispatch({ kind: "error", message: "Operation retry is no longer offered; no input sent." });
        return false;
      }
      retryOperationInFlightRef.current = true;
      try {
        const promptId = newRandomId();
        const result = await dispatchPromptNow(promptId, text, attachments, undefined, false, false, observeExpected);
        if (result.kind === "retryable_failure" || result.kind === "unconfirmed" || result.kind === "queued") {
          dispatchQueueAction(sessionId, {
            kind: "mark_prompt_unconfirmed",
            id: promptId,
            text,
            attachments: attachmentPreviews(attachments),
            message: "Delivery of this operation is unconfirmed. Inspect the conversation before sending again.",
          });
          // Consume this draft: another Send must not repeat possibly delivered input under a new ID.
          return true;
        }
        if (result.kind !== "dispatched") {
          dispatchQueueAction(sessionId, { kind: "rollback_optimistic_prompt", id: promptId });
          dispatchQueueAction(sessionId, { kind: "prompt_answered", promptId });
        }
        if (result.kind === "worker_not_ready") {
          dispatch({ kind: "error", message: "The existing Agent is unavailable; input was not queued or replayed." });
        } else if (result.kind === "non_retryable_failure" && result.message) {
          dispatch({ kind: "error", message: result.message });
        }
        return result.kind === "dispatched";
      } finally {
        retryOperationInFlightRef.current = false;
      }
    },
    [inputStateRef, connectionStatusRef, dispatchPromptNow, sessionId],
  );

  const queueMigrationEligible = status === "open" && canSubmitPromptIntent(state);
  /** Resends a refused prompt as it was sent, attachments included. */
  const retryRejectedPrompt = useCallback(
    async (prompt: RejectedPrompt) => {
      const loaded = await Promise.all((prompt.attachments ?? []).map(loadStoredAttachment));
      const attachments = loaded.filter((a): a is PromptAttachmentInput => a !== null);
      // A partial resend would differ from what the user sent.
      if (attachments.length < loaded.length) {
        dispatch({
          kind: "error",
          message:
            "Could not reload this prompt's attachments, so it was not resent. Copy its text to send it without them.",
        });
        return;
      }
      const outcome = await sendPrompt(prompt.text, attachments.length > 0 ? attachments : undefined);
      // The Rejected entry stays to retry or copy from, so the row goes and the strip says why.
      if (outcome.kind !== "unsent" || !sessionId) return;
      const message = outcome.message ?? outcome.reason;
      if (outcome.rowId) dispatchQueueAction(sessionId, { kind: "unsent_prompt_restored", id: outcome.rowId, message });
      else dispatchQueueAction(sessionId, { kind: "error", message });
    },
    [sendPrompt, sessionId],
  );

  // Start replays once per Session. Polls share the same deadline while the replays continue in order.
  const queueMigrationRef = useRef(new Map<string, { ready: Promise<void>; skipped: Set<string> }>());
  useEffect(() => {
    if (!sessionId) return;
    const targets = queueAckTargets.get(sessionId) ?? new Map<Dispatch<Action>, () => boolean>();
    targets.set(dispatch, () => connectionStatusRef.current === "open" && canSubmitPromptIntent(inputStateRef.current));
    queueAckTargets.set(sessionId, targets);
    return () => {
      targets.delete(dispatch);
      if (!targets.size && queueAckTargets.get(sessionId) === targets) queueAckTargets.delete(sessionId);
    };
  }, [sessionId]);
  useEffect(() => {
    if (!sessionId || !queueMigrationEligible) return;
    const resume = (ids: Iterable<string>) => {
      const skipped = queueMigrationRef.current.get(sessionId)?.skipped;
      if (!skipped?.size) return;
      const retry = new Set([...ids].filter((id) => skipped.has(id) && !isQueuedReplayBlocked(sessionId, id)));
      for (const id of retry) skipped.delete(id);
      resumeDeferredPosts(sessionId, retry, refreshQueue, skipped);
    };
    // A release can land while the connection is closed.
    resume(queueMigrationRef.current.get(sessionId)?.skipped ?? []);
    return onQueueClearRelease(sessionId, resume);
  }, [sessionId, queueMigrationEligible]);
  // The sidebar badge takes this browser's count only between the first queue list after an open and the close.
  const queueListedRef = useRef(false);
  useEffect(() => {
    if (!sessionId || status !== "open") return;
    return () => {
      queueListedRef.current = false;
      setLiveQueueCount(sessionId, null);
    };
  }, [sessionId, status]);
  useEffect(() => {
    // eslint-disable-next-line react-you-might-not-need-an-effect/no-event-handler -- syncs reducer state to the sidebar's store
    if (!sessionId || status !== "open" || !queueListedRef.current) return;
    setLiveQueueCount(sessionId, visibleState.queuedPrompts.length);
  }, [sessionId, status, visibleState.queuedPrompts]);
  useEffect(() => {
    if (!sessionId || status !== "open" || (queueClearState && queueClearState !== "resumable")) return;
    let cancelled = false;
    let migration = queueMigrationRef.current.get(sessionId);
    if (!migration && queueMigrationEligible) {
      const pending = queuedPromptsRef.current.filter((q) => q.pending);
      const skipped = new Set<string>();
      const ready = waitForReplays(migrateQueue(sessionId, pending, skipped), refreshQueue);
      migration = { ready, skipped };
      queueMigrationRef.current.set(sessionId, migration);
    }
    const ready = migration?.ready;
    let retry: ReturnType<typeof setTimeout> | undefined;
    void (async () => {
      await ready;
      if (cancelled) return;
      for (const delay of [...QUEUE_LIST_RETRY_MS, null]) {
        let rows: ServerQueuedPrompt[] | null;
        let queueAtRead: QueuedPrompt[];
        let mutations: number;
        do {
          if (cancelled) return;
          mutations = queueMutations;
          queueAtRead = queuedPromptsRef.current;
          rows = await listServerQueue(sessionId);
          if (cancelled) return;
          const pending = queueWrites.get(sessionId);
          if (pending?.size) await Promise.allSettled(pending.keys());
          if (cancelled) return;
          // An overlapping list can miss a mutation.
        } while (rows !== null && (queueMutations !== mutations || queueAtRead !== queuedPromptsRef.current));
        if (rows !== null) {
          const order = queueAdmissionOrder.get(sessionId);
          if (order?.clear && order.clear.state !== "resumable") return;
          if (order) {
            for (const row of rows) order.pending.delete(row.id);
            forgetSettledOrder(sessionId, order);
          }
          queueListedRef.current = true;
          dispatch({ kind: "hydrate_server_queue", rows, queueAtRead });
          return;
        }
        // A failed list must not replace the rows on screen. The sidebar falls back to the polled
        // count while this retries, then waits for the next trigger.
        queueListedRef.current = false;
        setLiveQueueCount(sessionId, null);
        if (delay === null) return;
        await new Promise((resolve) => (retry = setTimeout(resolve, delay)));
      }
    })();
    return () => {
      cancelled = true;
      clearTimeout(retry);
    };
  }, [
    sessionId,
    status,
    state.turnActive,
    queuedPromptsRef,
    polledQueuedCount,
    queueClearState,
    queueRefresh,
    queueMigrationEligible,
  ]);
  const shownSentKey = useMemo(() => JSON.stringify(pendingIdsShownSent(state)), [state]);
  // Runs after the effect above, so the first replay of stored rows comes first. A turn change or a reconnect asks again.
  useEffect(() => {
    // eslint-disable-next-line react-you-might-not-need-an-effect/no-event-handler -- reconciles rows with the Daemon; no user event starts it
    if (!sessionId || !queueMigrationEligible) return;
    const ids = new Set(JSON.parse(shownSentKey) as string[]);
    const migration = queueMigrationRef.current.get(sessionId);
    if (migration && ids.size) recheckPendingRows(sessionId, ids, migration.skipped, refreshQueue);
  }, [sessionId, queueMigrationEligible, state.turnActive, shownSentKey]);

  // Queue mutations are optimistic; a failed server call puts the row back or lists the queue again.
  const removeQueuedPrompt = useCallback(
    (id: string) => {
      const row = queuedPromptsRef.current.find((q) => q.id === id);
      const held = row?.held;
      if (!held) dispatch({ kind: "dequeue_prompt", id });
      if (!sessionId) return;
      if (queueAdmissionOrder.get(sessionId)?.waiting.delete(id)) return;
      markQueuedRemoved(sessionId, [id]);
      bumpQueueMutations();
      const settle = (result: "removed" | "gone") => {
        if (result === "removed") queuePosts.get(sessionId)?.taken.add(id);
        dispatchQueueAction(sessionId, { kind: "dequeue_prompt", id }, true);
      };
      const remove = async () => {
        const removals: string[] = [];
        const requests: Promise<RemovalAnswer>[] = [];
        const attempt = () => {
          const removal = newRandomId();
          const request = removeServerQueuedPrompt(sessionId, id, removal);
          removals.push(removal);
          requests.push(request);
          return beforeDeadline(request, WRITE_RECEIPT_DEADLINE_MS);
        };
        const mayRun = (answer: RemovalAnswer | undefined) => answer === undefined || answer === "unanswered";
        let result = await attempt();
        let unresolved = mayRun(result);
        // The queue list omits a row during its handoff; a second DELETE waits for the outcome, and
        // answers "gone" when only the first response was lost.
        if (result !== undefined && !tookRow(result)) {
          result = await attempt();
          unresolved ||= mayRun(result);
        }
        if (result === "removed" || result === "gone") return settle(result);
        const owner = `remove:${id}:${++queueRemovals}`;
        if (unresolved) {
          // Withdraw every DELETE sent, so none can remove an edit made once this settles.
          const late = async () => {
            let outcome = await settleUnanswered(sessionId, id, removals, requests);
            // A first DELETE that fails late still gets its second one.
            if (outcome === "failed" && requests.length === 1) {
              await attempt();
              outcome = await settleUnanswered(sessionId, id, removals, requests);
            }
            if (!tookRow(outcome)) return;
            bumpQueueMutations();
            settle(outcome);
            dispatchQueueAction(sessionId, { kind: "clear_error", owner });
          };
          holdEditsDuring(sessionId, id, late());
        }
        if (row && !held) showServerQueued(sessionId, id, row.text, row.attachments);
        dispatchQueueAction(sessionId, { kind: "error", message: QUEUE_REMOVE_FAILED, owner });
        refreshQueue();
      };
      trackQueueWrite(sessionId, remove());
    },
    [sessionId, queuedPromptsRef],
  );

  // A state rebuilt from the cache starts without the rows this tab still holds.
  useEffect(() => {
    for (const id of queueRemovalHolds.get(sessionId ?? "")?.keys() ?? []) {
      dispatch({ kind: "removal_unresolved", id, unresolved: true });
    }
  }, [sessionId]);

  const editQueuedPrompt = useCallback(
    async (id: string, text: string): Promise<boolean> => {
      if (
        !sessionId ||
        queueRemovalHolds.get(sessionId)?.has(id) ||
        Array.from(queueWrites.get(sessionId)?.values() ?? []).includes(id)
      )
        return false;
      const pending = queuedPromptsRef.current.some((q) => q.id === id && q.pending);
      dispatch({ kind: "edit_queued_prompt", id, text });
      const waiting = queueAdmissionOrder.get(sessionId)?.waiting;
      if (waiting?.has(id)) {
        waiting.set(id, text);
        return true;
      }
      const savedByPost = markQueuedEdited(sessionId, id, text);
      bumpQueueMutations();
      const write = editServerQueuedPrompt(sessionId, id, text).then((result) => {
        if (result === "saved") {
          // An in-flight POST still owns reconciliation of pending edits.
          if (!queuePosts.has(sessionId)) {
            dispatchQueueAction(sessionId, { kind: "confirm_queued_prompt", id, text });
          }
          return true;
        }
        if (result === "gone" && pending) return savedByPost;
        if (result === "gone") {
          dispatchQueueAction(sessionId, { kind: "dequeue_prompt", id });
        } else if (typeof result === "object") {
          dispatchQueueAction(sessionId, { kind: "confirm_queued_prompt", id, text });
        }
        dispatchQueueAction(sessionId, {
          kind: "error",
          message:
            result === "gone"
              ? "The queued prompt has left the queue."
              : result === "failed"
                ? QUEUE_EDIT_FAILED
                : result.conflict,
        });
        refreshQueue();
        return false;
      });
      trackQueueWrite(sessionId, write, id);
      return write;
    },
    [sessionId, queuedPromptsRef],
  );

  const clearQueue = useCallback(
    (ids: readonly string[]) => {
      if (sessionId) startQueueClear(sessionId, ids, refreshQueue);
    },
    [sessionId],
  );

  const resumeAfterClear = useCallback(() => {
    const clear = sessionId ? queueAdmissionOrder.get(sessionId)?.clear : undefined;
    if (clear?.state === "resumable") clear.resume();
  }, [sessionId]);

  // Never bind this to Escape: an accidental press would abort work the user meant to keep.
  const hostPromptIntent = state.hostPromptIntent;
  const performCancelPrompt = useCallback(async (): Promise<string | null> => {
    if (!sessionId || !ownsLiveAcpActions(sessionId, actionOwner)) return NATIVE_INPUT_UNCONFIRMED;
    const current = inputStateRef.current;
    if (current.hostPromptIntent !== hostPromptIntent) return NATIVE_INPUT_UNCONFIRMED;
    const hostIntent =
      current.nativeSnapshotSeq != null &&
      Number.isFinite(current.nativeSnapshotSeq) &&
      current.connectionUnavailable === null
        ? current.hostPromptIntent
        : null;
    if (!hostIntent && !requireNativeInput()) return NATIVE_INPUT_UNCONFIRMED;
    const request: RequestInit = { method: "POST" };
    if (hostIntent) {
      request.headers = { "Content-Type": "application/json" };
      request.body = JSON.stringify({ host_prompt_intent: hostIntent });
    }
    const message = await postErrorMessage(acpUrl(sessionId, "cancel"), request, ["cancel", "cancelling"]);
    if (message && ownsLiveAcpActions(sessionId, actionOwner)) dispatch({ kind: "error", message });
    return message;
  }, [sessionId, actionOwner, hostPromptIntent, requireNativeInput]);
  const cancelPrompt = useCallback(async () => (await performCancelPrompt()) === null, [performCancelPrompt]);

  const performCancelSubagent = useCallback(
    async (childId: string): Promise<string | null> => {
      if (!sessionId || !ownsLiveAcpActions(sessionId, actionOwner)) return NATIVE_INPUT_UNCONFIRMED;
      if (!requireNativeInput()) return NATIVE_INPUT_UNCONFIRMED;
      const message = await cancelSubagent(sessionId, childId);
      if (message && ownsLiveAcpActions(sessionId, actionOwner)) dispatch({ kind: "error", message });
      return message;
    },
    [sessionId, actionOwner, requireNativeInput],
  );
  const cancelSubagentById = useCallback(
    async (childId: string) => {
      await performCancelSubagent(childId);
    },
    [performCancelSubagent],
  );

  useLayoutEffect(() => {
    if (!sessionId) return;
    return registerLiveAcpActions(sessionId, actionOwner, {
      cancelPrompt: performCancelPrompt,
      cancelSubagent: performCancelSubagent,
    });
  }, [sessionId, actionOwner, performCancelPrompt, performCancelSubagent]);

  const steerable = !!state.promptCapabilities?.steering && !state.cancelling && !state.compacting;

  // A non-steerable running turn is cancelled and the server drains the row instead.
  const sendQueuedNow = useCallback(
    async (prompt: QueuedPrompt) => {
      const sid = sessionIdRef.current;
      if (!sid) return;
      if (!requireNativeInput(undefined, "prompt_intent")) return;
      if (state.turnActive && !steerable) {
        await cancelPrompt();
        return;
      }
      // Removing a row whose bytes live only on the server would delete them before the send.
      if (prompt.attachments?.some((a) => !a.dataB64)) return;
      // The daemon consumes the row once it accepts the send, so the drain can't also deliver it
      // and a plugin-sent row keeps the sender it stored.
      const admitted = await orderQueueAdmission(sid, async () => {
        dispatch({ kind: "dequeue_prompt", id: prompt.id });
        const result = await dispatchPromptNow(prompt.id, prompt.text, prompt.attachments, prompt.id);
        // The daemon keeps the row until it accepts the send.
        if (result.kind === "unconfirmed") {
          dispatchQueueAction(sid, { kind: "rollback_optimistic_prompt", id: prompt.id });
          dispatchQueueAction(sid, { kind: "error", message: result.message });
        } else if (result.kind === "queued") {
          showServerQueued(sid, result.queuedId, prompt.text, prompt.attachments, result.submissionId);
        } else if (
          result.kind === "retryable_failure" ||
          result.kind === "worker_not_ready" ||
          result.kind === "non_retryable_failure"
        ) {
          // Back in the queue, so no row is labelled: the strip says why.
          if (result.kind !== "worker_not_ready" && result.message)
            dispatchQueueAction(sid, { kind: "error", message: result.message });
          dispatchQueueAction(sid, { kind: "rollback_optimistic_prompt", id: prompt.id });
          showServerQueued(sid, prompt.id, prompt.text, prompt.attachments);
        }
      });
      if (!admitted) reportError(CLEAR_UNCONFIRMED_MESSAGE);
    },
    [sessionIdRef, state.turnActive, steerable, cancelPrompt, dispatchPromptNow, requireNativeInput],
  );

  // Pessimistic: the value changes when the adapter confirms; pending only dims the clicked option.
  const setConfigOption = useCallback(
    async (configId: string, value: string) => {
      if (!sessionId) return;
      if (!requireNativeInput()) return;
      dispatch({ kind: "set_pending_config_option", configId, value });
      const message = await postErrorMessage(
        acpUrl(sessionId, "config-option"),
        jsonPost({ config_id: configId, value }),
        [`set ${configId}`, `setting ${configId}`],
        () => dispatch({ kind: "clear_pending_config_option_if_match", configId, value }),
      );
      if (message) dispatch({ kind: "error", message });
    },
    [sessionId, requireNativeInput],
  );

  // The server publishes the resulting Stopped event; no client-side Stopped is fabricated.
  const hostOnlyForceRefused = hostPromptIntent != null && !(state.turnActive && nativeInputAvailable(state));
  const forceEndTurn = useCallback(async () => {
    if (!sessionId || !ownsLiveAcpActions(sessionId, actionOwner) || hostOnlyForceRefused) return;
    if (inputStateRef.current.hostPromptIntent !== hostPromptIntent) return;
    lastActivityRef.current = Date.now();
    const message = await postErrorMessage(acpUrl(sessionId, "force_end_turn"), { method: "POST" }, [
      "force end turn",
      "forcing end turn",
    ]);
    if (message && ownsLiveAcpActions(sessionId, actionOwner)) dispatch({ kind: "error", message });
  }, [sessionId, actionOwner, hostOnlyForceRefused, hostPromptIntent, inputStateRef, lastActivityRef]);

  const dismissers = useMemo(
    () => ({
      dismissError: () => dispatch({ kind: "clear_error" }),
      dismissPrimer: () => dispatch({ kind: "dismiss_primer" }),
      dismissCompactionReminder: () => dispatch({ kind: "dismiss_compaction_reminder" }),
      dismissRejectedPrompt: (id: string) => dispatch({ kind: "dismiss_rejected_prompt", id }),
      dismissModeSwitchFailed: () => dispatch({ kind: "dismiss_mode_switch_failed" }),
      dismissSessionNotice: (id: string) => dispatch({ kind: "dismiss_session_notice", id }),
      dismissConfigOptionSwitchFailed: () => dispatch({ kind: "dismiss_config_option_switch_failed" }),
      markRestartStarted: (epoch: number, retriedError?: string) =>
        dispatch({ kind: "restart_started", epoch, retriedError }),
      markRestartFailed: (epoch: number, message: string, code?: string) =>
        dispatch({ kind: "restart_failed", epoch, message, code }),
    }),
    [],
  );

  // What a caller does with an unsent prompt's row: drop it once the text is back in the field, or label it. A send refused before it had a row gets one, labelled,
  // when the field can't take it back.
  const unsentRows = useMemo(
    () => ({
      keepNotSent: (text: string, attachments?: PromptAttachmentInput[], reason?: string) => {
        if (!sessionId) return;
        const previews = attachmentPreviews(attachments);
        dispatchQueueAction(sessionId, {
          kind: "keep_not_sent_prompt",
          id: newRandomId(),
          text,
          attachments: previews,
          reason,
        });
      },
      restoreUnsentPrompt: (id: string, message?: string) => {
        if (sessionId) dispatchQueueAction(sessionId, { kind: "unsent_prompt_restored", id, message });
      },
      markPromptNotSent: (id: string, text: string, attachments?: PromptAttachmentInput[], reason?: string) => {
        if (sessionId)
          dispatchQueueAction(sessionId, {
            kind: "mark_prompt_not_sent",
            id,
            text,
            attachments: attachmentPreviews(attachments),
            reason,
          });
      },
      /** A failed send that left no labelled row (its text went back): the strip says why. */
      showSendFailure: (message: string) => {
        if (sessionId) dispatchQueueAction(sessionId, { kind: "error", message });
      },
      dismissLabelledPrompt: (id: string, attempt: number | undefined, browserLabel?: number | null) => {
        if (sessionId) dispatchQueueAction(sessionId, { kind: "dismiss_labelled_prompt", id, attempt, browserLabel });
      },
      /** Dismiss for a put back attempt: its server row leaves the transcript too. */
      removeLabelledPrompt: (id: string, attempt: number | undefined, browserLabel?: number | null) => {
        if (sessionId)
          dispatchQueueAction(sessionId, { kind: "dismiss_labelled_prompt", id, attempt, browserLabel, remove: true });
      },
    }),
    [sessionId],
  );

  return {
    state: visibleState,
    queueClearState,
    ...connection,
    maxRetries: ACP_MAX_RETRIES,
    resolveApproval,
    resolveElicitation,
    sendPrompt,
    retryOperation,
    retryRejectedPrompt,
    cancelPrompt,
    cancelSubagent: cancelSubagentById,
    forceEndTurn,
    ...dismissers,
    ...unsentRows,
    removeQueuedPrompt,
    editQueuedPrompt,
    clearQueue,
    resumeAfterClear,
    sendQueuedNow,
    canSendQueuedNow: status === "open" && canSubmitPromptIntent(state) && workerState !== "stopping",
    /** Send now would cancel a running, non-steerable turn rather than send immediately. */
    sendNowInterruptsTurn: state.turnActive && !steerable,
    setConfigOption,
  };
}
