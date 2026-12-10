// Structured view session: reduces the ACP stream into AcpState and exposes the user's actions.
// Failed actions surface through `state.lastError` rather than being silently lost.

import { useCallback, useEffect, useMemo, useReducer, useRef, type Dispatch } from "react";
import {
  emptyAcpState,
  SANDBOX_LOGIN_REQUIRED_CODE,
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
  reportAcpInteraction,
  setSessionSnooze,
  type ServerQueuedPrompt,
} from "../lib/api";
import { classifyResolveResponse, reducer, type Action } from "./acpSession/reducer";
import { ACP_MAX_RETRIES, useAcpConnection } from "./acpSession/useAcpConnection";
import {
  cacheGet,
  cacheSet,
  flushPersist,
  isQueuedReplayBlocked,
  persistQueueClearPause,
  sweepExpiredStorage,
} from "./acpSession/stateCache";
import { setLiveQueueCount } from "../lib/acpStateStorage";
import { newRandomId } from "../lib/randomId";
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
  | { kind: "retryable_failure" }
  | { kind: "non_retryable_failure" };

/** `/acp/prompt` 202 body (Rust `PromptDispatchResponse`). */
interface PromptDispatchBody {
  disposition?: "sent" | "steered" | "queued";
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

/** Self-identifies the dashboard to the daemon, which records it as the prompt's origin. */
const PROMPT_ORIGIN_HEADERS = { "X-Aoe-Prompt-Origin": "dashboard" };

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

/** POST and report a failure as `Could not <verb>` or `Network error <gerund>`, calling `onFail` first. */
async function postReportingErrors(
  dispatch: Dispatch<Action>,
  url: string,
  init: RequestInit,
  [verb, gerund]: [string, string],
  onFail?: () => void,
): Promise<void> {
  try {
    const res = await fetch(url, init);
    if (res.ok) return;
    const detail = await safeText(res);
    onFail?.();
    dispatch({ kind: "error", message: `Could not ${verb} (${res.status}). ${detail}`.trim() });
  } catch (e) {
    onFail?.();
    dispatch({ kind: "error", message: `Network error ${gerund}: ${describeError(e)}` });
  }
}

// POSTs of queued rows belong to the Session, not to a mounted hook. Re-sends of rows the server
// never confirmed and prompts queued while open run one after another, and each skips a row an
// earlier one posted. A removal or edit meanwhile finds no row on the server yet, so it is applied
// to the POST, or after it when the POST was already in flight.
interface QueuePosts {
  tail?: Promise<void>;
  posting?: { id: string; fresh: boolean; response: ReturnType<typeof enqueueServerPrompt>; confirm: () => void };
  posted: Set<string>;
  removed: Set<string>;
  edited: Map<string, string>;
  unconfirmed: Map<string, boolean>;
}
const queuePosts = new Map<string, QueuePosts>();
const queueClears = new Map<string, { ids: ReadonlySet<string>; deferred: Set<string> }>();
const QUEUE_POST_FAILED = "Couldn't queue your message on the server; it may not send. Remove it and try again.";
// The mounted hooks showing each Session; with none, an acknowledgment goes to its stored state.
type QueueAckTarget = (action: Action, relist: boolean) => void;
const queueAckTargets = new Map<string, Set<QueueAckTarget>>();

export function pendingRowIds(state: AcpState): ReadonlySet<string> {
  return new Set(state.queuedPrompts.filter((q) => q.pending).map((q) => q.id));
}

/** True when a row became pending (enqueued) or stopped being pending (confirmed, removed, delivered). */
export function pendingRowsChanged(before: ReadonlySet<string>, state: AcpState): boolean {
  const now = pendingRowIds(state);
  return now.size !== before.size || [...now].some((id) => !before.has(id));
}

function acknowledgeQueued(sessionId: string, action: Action, relist = false): void {
  const targets = queueAckTargets.get(sessionId);
  // Update the cache before a remount can replay a selected row.
  if (!targets?.size || action.kind === "clear_queue" || action.kind === "defer_queue_posts") {
    const stored = cacheGet(sessionId);
    if (stored) {
      cacheSet(sessionId, reducer(stored, action));
      flushPersist(sessionId);
    }
  }
  for (const target of targets ?? []) target(action, relist);
}

function postQueuedInOrder(sessionId: string, task: (entry: QueuePosts) => Promise<void>): Promise<void> {
  const entry: QueuePosts = queuePosts.get(sessionId) ?? {
    posted: new Set<string>(),
    removed: new Set<string>(),
    edited: new Map<string, string>(),
    unconfirmed: new Map<string, boolean>(),
  };
  const run = (entry.tail ?? Promise.resolve()).then(() => task(entry));
  entry.tail = run;
  queuePosts.set(sessionId, entry);
  const settle = () => {
    if (entry.tail !== run) return;
    entry.tail = undefined;
    if (entry.unconfirmed.size === 0) queuePosts.delete(sessionId);
  };
  run.then(settle, settle);
  return run;
}

async function postQueuedRow(
  sessionId: string,
  entry: QueuePosts,
  row: Parameters<typeof enqueueServerPrompt>[1],
  fresh = false,
): Promise<"settled" | "deferred" | "failed"> {
  if (entry.posted.has(row.id) || entry.removed.has(row.id)) return "settled";
  const clearing = queueClears.get(sessionId);
  if (clearing?.ids.has(row.id)) {
    clearing.deferred.add(row.id);
    return "deferred";
  }
  if (cacheGet(sessionId)?.queuedPrompts.some((q) => q.id === row.id && q.clearPending)) return "deferred";
  if (isQueuedReplayBlocked(sessionId, row.id)) return "deferred";
  let sent = entry.edited.get(row.id) ?? row.text;
  const observed = Promise.withResolvers<"accepted">();
  const response = Promise.race([enqueueServerPrompt(sessionId, { ...row, text: sent }), observed.promise]);
  entry.posting = { id: row.id, fresh, response, confirm: () => observed.resolve("accepted") };
  const outcome = await response;
  entry.posting = undefined;
  if (outcome !== "accepted") {
    if (outcome === "unconfirmed" && !entry.removed.has(row.id)) entry.unconfirmed.set(row.id, fresh);
    return "failed";
  }
  entry.unconfirmed.delete(row.id);
  // A DELETE or PATCH sent while this POST was in flight may have reached the server first.
  if (entry.removed.has(row.id)) {
    await removeServerQueuedPrompt(sessionId, row.id);
    return "settled";
  }
  let latest = entry.edited.get(row.id);
  while (latest !== undefined && latest !== sent) {
    sent = latest;
    await editServerQueuedPrompt(sessionId, row.id, sent);
    latest = entry.edited.get(row.id);
  }
  entry.posted.add(row.id);
  // Confirmed, so a list that no longer has it (delivered) drops it instead of keeping it to re-send.
  bumpQueueMutations();
  acknowledgeQueued(sessionId, { kind: "confirm_queued_prompt", id: row.id });
  return "settled";
}

async function selectedEnqueuesSettled(sessionId: string, ids: ReadonlySet<string>): Promise<boolean> {
  const entry = queuePosts.get(sessionId);
  if (!entry) return true;
  const posting = entry.posting;
  if (posting && ids.has(posting.id)) {
    if (posting.fresh) {
      // Seeing a newly minted id confirms this POST, even while its reply is stalled.
      // A replay may already have an older row with the same id.
      const observed = listServerQueue(sessionId).then((rows) => {
        if (rows?.some((row) => row.id === posting.id)) posting.confirm();
        return posting.response;
      });
      await Promise.race([posting.response, observed]);
    } else {
      await posting.response;
    }
  }
  const unconfirmed = [...entry.unconfirmed].filter(([id]) => ids.has(id));
  if (!unconfirmed.length) return true;
  if (unconfirmed.some(([, fresh]) => !fresh)) return false;
  const rows = await listServerQueue(sessionId);
  return unconfirmed.every(([id]) => rows?.some((row) => row.id === id));
}

function migrateQueue(sessionId: string, rows: QueuedPrompt[]): Promise<void> {
  return postQueuedInOrder(sessionId, async (entry) => {
    for (const q of rows) {
      await postQueuedRow(sessionId, entry, { id: q.id, text: q.text, attachments: q.attachments });
    }
  });
}

function markQueuedRemoved(sessionId: string, ids: Iterable<string>): void {
  const clearing = queueClears.get(sessionId);
  const entry = queuePosts.get(sessionId);
  for (const id of ids) {
    clearing?.deferred.delete(id);
    entry?.removed.add(id);
    entry?.unconfirmed.delete(id);
  }
  if (entry && !entry.tail && !entry.unconfirmed.size) queuePosts.delete(sessionId);
}

function markQueuedEdited(sessionId: string, id: string, text: string): void {
  queuePosts.get(sessionId)?.edited.set(id, text);
}

// A list crossing a queue acknowledgment can be stale. Another session's bump only costs a re-list.
let queueMutations = 0;

function bumpQueueMutations(): void {
  queueMutations += 1;
}

// Lists wait for their session's edits and removals to settle.
const queueWrites = new Map<string, Set<Promise<unknown>>>();

function trackQueueWrite(sessionId: string, write: Promise<unknown>): void {
  const tracked: Promise<unknown> = write.finally(() => {
    const writes = queueWrites.get(sessionId);
    writes?.delete(tracked);
    if (!writes?.size) queueWrites.delete(sessionId);
    bumpQueueMutations();
  });
  let writes = queueWrites.get(sessionId);
  if (!writes) queueWrites.set(sessionId, (writes = new Set()));
  writes.add(tracked);
}

/** Waits before re-listing after a failed queue list; then the next poll change or turn retries. */
const QUEUE_LIST_RETRY_MS = [2000, 5000, 15000];

export function useAcpSession(
  sessionId: string | null,
  /** Queued prompts can be sent immediately only while the worker is running. */
  workerState: "absent" | "resuming" | "running" | "stopping" = "running",
  archivedAt: string | null = null,
  snoozedUntil: string | null = null,
  /** The session list's `queued_count`; a change means another client may have changed the queue. */
  polledQueuedCount?: number,
) {
  sweepExpiredStorage();
  const [state, dispatch] = useReducer(reducer, sessionId, initialState);
  const [queueRefresh, refreshQueue] = useReducer((version: number) => version + 1, 0);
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

  // Resolvers throw on failure so the card re-enables and the same nonce can be resubmitted.
  const resolveApproval = useCallback(
    async (nonce: string, decision: ApprovalDecision, optionId?: string) => {
      if (!sessionId) return;
      let res: Response;
      try {
        res = await fetch(
          acpUrl(sessionId, `approvals/${encodeURIComponent(nonce)}`),
          jsonPost(optionId === undefined ? { decision } : { decision, option_id: optionId }),
        );
      } catch (e) {
        dispatch({ kind: "error", message: `Network error resolving approval: ${describeError(e)}` });
        throw e;
      }
      const detail = res.ok ? "" : await safeText(res);
      const outcome = classifyResolveResponse("approval", res.ok, res.status, detail, nonce);
      if (outcome.kind === "resolved") {
        dispatch({ kind: "approval_resolved_locally", nonce });
        return;
      }
      dispatch({ kind: "error", message: outcome.message });
      throw new Error(outcome.message);
    },
    [sessionId],
  );

  const resolveElicitation = useCallback(
    async (nonce: string, resolution: ElicitationResolution) => {
      if (!sessionId) return;
      let res: Response;
      try {
        res = await fetch(acpUrl(sessionId, `elicitations/${encodeURIComponent(nonce)}`), jsonPost(resolution));
      } catch (e) {
        dispatch({ kind: "error", message: `Network error resolving question: ${describeError(e)}` });
        throw e;
      }
      const detail = res.ok ? "" : await safeText(res);
      const outcome = classifyResolveResponse("elicitation", res.ok, res.status, detail, nonce);
      if (outcome.kind === "resolved") {
        dispatch({ kind: "elicitation_resolved_locally", nonce, resolution });
        return;
      }
      dispatch({ kind: "error", message: outcome.message });
      throw new Error(outcome.message);
    },
    [sessionId],
  );

  // POST a prompt behind an optimistic overlay row keyed by its prompt_id and report the outcome.
  const dispatchPromptNow = useCallback(
    async (text: string, attachments?: PromptAttachmentInput[], queuedPromptId?: string): Promise<PromptSendResult> => {
      if (!sessionId) return { kind: "retryable_failure" };
      const previews: AcpAttachment[] = (attachments ?? []).map((a, i) => ({
        id: `local-${Date.now()}-${i}`,
        kind: a.kind,
        mimeType: a.mimeType,
        name: a.name,
        size: Math.floor((a.dataB64.length * 3) / 4),
        url: `data:${a.mimeType};base64,${a.dataB64}`,
      }));
      const promptId = newRandomId();
      dispatch({ kind: "user_prompt", id: promptId, text, attachments: previews.length > 0 ? previews : undefined });
      lastActivityRef.current = Date.now();
      try {
        const res = await fetch(
          acpUrl(sessionId, "prompt"),
          jsonPost(
            {
              text,
              prompt_id: promptId,
              ...(queuedPromptId ? { queued_prompt_id: queuedPromptId } : {}),
              attachments: (attachments ?? []).map((a) => ({
                kind: a.kind,
                mime_type: a.mimeType,
                data: a.dataB64,
                name: a.name,
              })),
            },
            PROMPT_ORIGIN_HEADERS,
          ),
        );
        if (!res.ok) {
          const body = await safeText(res, Infinity);
          const detail = body.slice(0, 200);
          if (res.status === 409 && detail.startsWith("queued_prompt_gone")) {
            dispatch({ kind: "rollback_optimistic_prompt", id: promptId });
            return { kind: "queued_gone" };
          }
          const kept = keptPrompt(res.status, body);
          if (kept) {
            // The queue cannot advance until the login: say what to run.
            if (kept.message) {
              dispatch({
                kind: "blocked_launch",
                message: kept.message,
                cause: kept.cause,
                promptId,
              });
            }
            return { kind: "queued", queuedId: kept.queuedId, submissionId: promptId };
          }
          const rejected = res.status >= 400 && res.status < 500;
          // The worker is not up yet (idle-stopped or parked): the caller re-queues it, so no banner.
          const workerNotReady = res.status === 503 && detail.startsWith("worker_not_ready");
          const settle = rejected
            ? "prompt_send_rejected"
            : workerNotReady
              ? "rollback_optimistic_prompt"
              : "settle_inflight_prompt";
          dispatch({ kind: settle, id: promptId });
          if (!workerNotReady) {
            dispatch({ kind: "error", message: `Could not send prompt (${res.status}). ${detail}`.trim() });
          }
          if (workerNotReady) return { kind: "worker_not_ready" };
          return { kind: rejected ? "non_retryable_failure" : "retryable_failure" };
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
        return { kind: "dispatched" };
      } catch (e) {
        // Settling is the safe direction: a false idle converges on the next frame, a false active never does.
        dispatch({ kind: "settle_inflight_prompt", id: promptId });
        dispatch({ kind: "error", message: `Network error sending prompt: ${describeError(e)}` });
        return { kind: "retryable_failure" };
      } finally {
        dispatch({ kind: "prompt_answered", promptId });
      }
    },
    [sessionId, lastActivityRef],
  );

  const enqueueServer = useCallback(
    (text: string, attachments?: PromptAttachmentInput[]) => {
      if (!sessionId) return;
      const id = `q-${newRandomId()}`;
      dispatch({ kind: "enqueue_prompt", id, text, attachments });
      reportAcpInteraction("prompt_queued");
      void postQueuedInOrder(sessionId, async (entry) => {
        if ((await postQueuedRow(sessionId, entry, { id, text, attachments }, true)) !== "failed") return;
        dispatch({ kind: "error", message: QUEUE_POST_FAILED });
      });
    },
    [sessionId],
  );

  const showServerQueued = useCallback(
    (id: string, text: string, attachments?: PromptAttachmentInput[], submissionId?: string) => {
      bumpQueueMutations();
      dispatch({ kind: "enqueue_prompt", id, text, attachments, submissionId });
      dispatch({ kind: "confirm_queued_prompt", id });
    },
    [],
  );

  const sendPrompt = useCallback(
    async (text: string, attachments?: PromptAttachmentInput[]) => {
      if (!sessionId) return;
      // An archived session never starts on a prompt; the daemon refuses it too.
      if (archivedAtRef.current) {
        dispatch({ kind: "error", message: "session is archived; unarchive it first" });
        return;
      }
      // The reconciler skips snoozed sessions, so wake them before sending.
      if (snoozedUntilRef.current && !(await setSessionSnooze(sessionId, null))) {
        dispatch({
          kind: "error",
          message: "Could not wake this session. Please retry, or unsnooze from the sidebar.",
        });
        return;
      }
      const result = await dispatchPromptNow(text, attachments);
      if (result.kind === "queued") {
        showServerQueued(result.queuedId, text, attachments, result.submissionId);
        reportAcpInteraction("prompt_queued");
        return;
      }
      // The daemon sent, resumed, and no worker arrived, so nothing was published. Keyed on its
      // answer, not on this client's view of which states are wakeable, which can lag the daemon.
      if (result.kind === "worker_not_ready") {
        enqueueServer(text, attachments);
      }
    },
    [sessionId, archivedAtRef, snoozedUntilRef, dispatchPromptNow, enqueueServer, showServerQueued],
  );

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
      await sendPrompt(prompt.text, attachments.length > 0 ? attachments : undefined);
    },
    [sendPrompt],
  );

  // The daemon owns and drains the queue; re-list on connect, at each turn change, and when the
  // polled count changes (not whenever it differs: optimistic rows here differ until the next
  // poll). The first list per session waits for rows the server never confirmed to be re-sent,
  // once each; a rerun must not cancel that. A confirmed row missing from the server was
  // drained and must not be re-created.
  const queueMigrationRef = useRef<Map<string, Promise<void>>>(new Map());
  useEffect(() => {
    if (!sessionId) return;
    const targets = queueAckTargets.get(sessionId) ?? new Set<QueueAckTarget>();
    const target: QueueAckTarget = (action, relist) => {
      dispatch(action);
      if (relist) refreshQueue();
    };
    queueAckTargets.set(sessionId, targets.add(target));
    return () => {
      targets.delete(target);
      if (!targets.size && queueAckTargets.get(sessionId) === targets) queueAckTargets.delete(sessionId);
    };
  }, [sessionId]);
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
    setLiveQueueCount(sessionId, state.queuedPrompts.length);
  }, [sessionId, status, state.queuedPrompts]);
  useEffect(() => {
    if (!sessionId || status !== "open") return;
    let cancelled = false;
    let migration = queueMigrationRef.current.get(sessionId);
    if (!migration) {
      migration = migrateQueue(
        sessionId,
        queuedPromptsRef.current.filter((q) => q.pending),
      );
      queueMigrationRef.current.set(sessionId, migration);
    }
    const migrated = migration;
    let retry: ReturnType<typeof setTimeout> | undefined;
    void (async () => {
      await migrated;
      for (const delay of [...QUEUE_LIST_RETRY_MS, null]) {
        let rows: ServerQueuedPrompt[] | null;
        let mutations: number;
        do {
          mutations = queueMutations;
          rows = await listServerQueue(sessionId);
          if (cancelled) return;
          const pending = queueWrites.get(sessionId);
          if (pending?.size) await Promise.allSettled(pending);
          if (cancelled) return;
          // A list that overlapped a local edit or removal would overwrite it; list again.
        } while (rows !== null && queueMutations !== mutations);
        if (rows !== null) {
          queueListedRef.current = true;
          dispatch({ kind: "hydrate_server_queue", rows });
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
  }, [sessionId, status, state.turnActive, queuedPromptsRef, polledQueuedCount, queueRefresh]);

  // Queue mutations are optimistic; a failed server call is corrected by the next hydrate.
  const removeQueuedPrompt = useCallback(
    (id: string) => {
      dispatch({ kind: "dequeue_prompt", id });
      if (!sessionId) return;
      markQueuedRemoved(sessionId, [id]);
      bumpQueueMutations();
      trackQueueWrite(sessionId, removeServerQueuedPrompt(sessionId, id));
    },
    [sessionId],
  );

  const editQueuedPrompt = useCallback(
    (id: string, text: string) => {
      dispatch({ kind: "edit_queued_prompt", id, text });
      if (!sessionId) return;
      markQueuedEdited(sessionId, id, text);
      bumpQueueMutations();
      trackQueueWrite(sessionId, editServerQueuedPrompt(sessionId, id, text));
    },
    [sessionId],
  );

  const clearQueue = useCallback(
    (visibleIds: readonly string[]) => {
      if (!sessionId || visibleIds.length === 0 || queueClears.has(sessionId)) return;
      const ids = new Set(visibleIds);
      const deferred = new Set<string>();
      queueClears.set(sessionId, { ids, deferred });
      bumpQueueMutations();
      const clear = async () => {
        const settled = await selectedEnqueuesSettled(sessionId, ids);
        const pending = (cacheGet(sessionId)?.queuedPrompts ?? []).filter((q) => q.pending && ids.has(q.id));
        const storedIds = pending.filter((q) => !q.attachments?.length).map((q) => q.id);
        const releasePause = settled && storedIds.length ? persistQueueClearPause(sessionId, storedIds) : undefined;
        const canClear = settled && releasePause !== null;
        const localPause = new Set(pending.filter((q) => q.attachments?.length && !q.clearPending).map((q) => q.id));
        if (canClear && localPause.size)
          acknowledgeQueued(sessionId, { kind: "defer_queue_posts", ids: localPause, defer: true });
        const outcome = canClear ? await clearServerQueue(sessionId, [...ids]) : "refused";
        queueClears.delete(sessionId);
        if (outcome === "accepted") {
          markQueuedRemoved(sessionId, ids);
          acknowledgeQueued(sessionId, { kind: "clear_queue", ids }, true);
          return;
        }
        if (outcome === "refused" || outcome === "unsupported") {
          releasePause?.();
          if (canClear && localPause.size)
            acknowledgeQueued(sessionId, { kind: "defer_queue_posts", ids: localPause, defer: false });
          if (deferred.size) {
            const resumed = postQueuedInOrder(sessionId, async (entry) => {
              const rows = cacheGet(sessionId)?.queuedPrompts ?? [];
              for (const { id, text, attachments } of rows.filter((q) => q.pending && deferred.has(q.id))) {
                if ((await postQueuedRow(sessionId, entry, { id, text, attachments })) === "failed") {
                  acknowledgeQueued(sessionId, { kind: "error", message: QUEUE_POST_FAILED }, true);
                }
              }
            });
            trackQueueWrite(sessionId, resumed);
          }
        }
        let message = "Could not clear queued prompts.";
        if (!settled) message += " Wait for the selected prompt to reach the Daemon and try again.";
        else if (!canClear) message += " Browser storage could not save the change.";
        else if (outcome === "unconfirmed") message += " The Daemon's response was unconfirmed.";
        else if (outcome === "unsupported") message += " Upgrade or restart the Daemon, then refresh the dashboard.";
        acknowledgeQueued(sessionId, { kind: "error", message }, true);
      };
      trackQueueWrite(sessionId, clear());
    },
    [sessionId],
  );

  // Never bind this to Escape: an accidental press would abort work the user meant to keep.
  const cancelPrompt = useCallback(async () => {
    if (!sessionId) return;
    await postReportingErrors(dispatch, acpUrl(sessionId, "cancel"), { method: "POST" }, ["cancel", "cancelling"]);
  }, [sessionId]);

  const cancelSubagentById = useCallback(
    async (childId: string) => {
      if (!sessionId) return;
      const message = await cancelSubagent(sessionId, childId);
      if (message) dispatch({ kind: "error", message });
    },
    [sessionId],
  );

  const steerable = !!state.promptCapabilities?.steering && !state.cancelling && !state.compacting;

  // A non-steerable running turn is cancelled and the server drains the row instead.
  const sendQueuedNow = useCallback(
    async (prompt: QueuedPrompt) => {
      const sid = sessionIdRef.current;
      if (!sid) return;
      if (state.turnActive && !steerable) {
        await cancelPrompt();
        return;
      }
      // Removing a row whose bytes live only on the server would delete them before the send.
      if (prompt.attachments?.some((a) => !a.dataB64)) return;
      // The daemon consumes the row once it accepts the send, so the drain can't also deliver it
      // and a plugin-sent row keeps the sender it stored.
      dispatch({ kind: "dequeue_prompt", id: prompt.id });
      const result = await dispatchPromptNow(prompt.text, prompt.attachments, prompt.id);
      // The daemon keeps the row until it accepts the send, so a refusal or a re-park leaves it queued.
      if (result.kind === "queued") {
        showServerQueued(result.queuedId, prompt.text, prompt.attachments, result.submissionId);
      } else if (
        result.kind === "retryable_failure" ||
        result.kind === "worker_not_ready" ||
        result.kind === "non_retryable_failure"
      ) {
        showServerQueued(prompt.id, prompt.text, prompt.attachments);
      }
    },
    [sessionIdRef, state.turnActive, steerable, cancelPrompt, dispatchPromptNow, showServerQueued],
  );

  // Pessimistic: the value changes when the adapter confirms; pending only dims the clicked option.
  const setConfigOption = useCallback(
    async (configId: string, value: string) => {
      if (!sessionId) return;
      dispatch({ kind: "set_pending_config_option", configId, value });
      await postReportingErrors(
        dispatch,
        acpUrl(sessionId, "config-option"),
        jsonPost({ config_id: configId, value }),
        [`set ${configId}`, `setting ${configId}`],
        () => dispatch({ kind: "clear_pending_config_option_if_match", configId, value }),
      );
    },
    [sessionId],
  );

  // The server publishes the resulting Stopped event; no client-side Stopped is fabricated.
  const forceEndTurn = useCallback(async () => {
    if (!sessionId) return;
    lastActivityRef.current = Date.now();
    await postReportingErrors(dispatch, acpUrl(sessionId, "force_end_turn"), { method: "POST" }, [
      "force end turn",
      "forcing end turn",
    ]);
  }, [sessionId, lastActivityRef]);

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
      markRestartFailed: (epoch: number, message: string) => dispatch({ kind: "restart_failed", epoch, message }),
    }),
    [],
  );

  return {
    state,
    ...connection,
    maxRetries: ACP_MAX_RETRIES,
    resolveApproval,
    resolveElicitation,
    sendPrompt,
    retryRejectedPrompt,
    cancelPrompt,
    cancelSubagent: cancelSubagentById,
    forceEndTurn,
    ...dismissers,
    removeQueuedPrompt,
    editQueuedPrompt,
    clearQueue,
    sendQueuedNow,
    canSendQueuedNow:
      status === "open" &&
      !state.workerStopped &&
      !state.workerRestarting &&
      // Same mirror: "Send now" is offered wherever a prompt can start a worker, which is what
      // lets a row queued before the park drain without waiting out the reset window.
      (workerState === "running" ||
        state.workerIdleStopped ||
        state.rateLimitRetriesExhausted ||
        state.rateLimitParked),
    /** Send now would cancel a running, non-steerable turn rather than send immediately. */
    sendNowInterruptsTurn: state.turnActive && !steerable,
    setConfigOption,
  };
}
