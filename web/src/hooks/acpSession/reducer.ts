// Client-side ACP reducer: control frames, the optimistic overlay, and the prompt queue.

import {
  appendElicitationAnswerRow,
  applyEvent,
  applyReducedState,
  deriveTurnActive,
  emptyAcpState,
  nativeInputAvailable,
  revokeNativeAuthority,
  mergePrependedActivity,
  mergeServerRows,
  mergeSnapshotRows,
  handoffKey,
  isLabelled,
  putBackKey,
  labelFailedHandoff,
  landedNotSent,
  patchServerRow,
  reduceFrames,
  summarizeAnswers,
  transcriptRowToActivity,
  webRendersServerRow,
  type AcpAttachment,
  type AcpFrame,
  type FailedHandoff,
  type AcpState,
  type ActivityRow,
  type ElicitationResolution,
  type PromptAttachmentInput,
  type QueuedPrompt,
  type ReducedState,
  type StartupCause,
  type TranscriptDelta,
  type TranscriptRow,
} from "../../lib/acpTypes";
import type { ServerQueuedPrompt } from "../../lib/api";

export type Action =
  | { kind: "frame"; frame: AcpFrame }
  | {
      kind: "reduced_state";
      state: ReducedState;
      unchanged: string[];
      seq?: number;
    }
  | { kind: "native_authority_pending" }
  | {
      kind: "frames";
      frames: AcpFrame[];
      rows?: ActivityRow[];
      /** Seq the log ended at when `rows` were read. */
      head?: number;
      oldestSeq?: number;
    }
  | { kind: "prepend"; rows: ActivityRow[]; head?: number; oldestSeq: number }
  | { kind: "handshake"; frames: AcpFrame[] }
  | { kind: "transcript_snapshot"; rows: ActivityRow[]; head?: number; keepExisting?: boolean; withdrawn?: string[] }
  | { kind: "transcript_append"; row: ActivityRow }
  | { kind: "transcript_patch"; row: ActivityRow }
  | { kind: "transcript_remove"; id: string }
  | { kind: "lagged"; skipped: number }
  | {
      kind: "user_prompt";
      text: string;
      attachments?: AcpAttachment[];
      id?: string;
      /** Sent after an earlier prompt was answered, so an error on screen may be that prompt's. */
      keepErrors?: boolean;
    }
  | { kind: "prompt_send_rejected"; id: string }
  | { kind: "settle_inflight_prompt"; id: string }
  | { kind: "rollback_optimistic_prompt"; id: string }
  /** The text of a refused send went back to the composer, so its row goes. `message` is the strip's error until the
   *  Daemon labels the prompt's server row, if it stored one. */
  | { kind: "unsent_prompt_restored"; id: string; message?: string }
  /** Carries the send and why it failed, so a row its view's cache lost meanwhile comes back labelled.
   *  `message` is raised as the strip's error when no label is left to say why (the server row landed). */
  | {
      kind: "mark_prompt_not_sent" | "mark_prompt_unconfirmed";
      id: string;
      text: string;
      attachments?: AcpAttachment[];
      reason?: string;
      message?: string;
    }
  /** A send refused before it had a row (a failed wake, an archived Session): kept as a Not sent row, never sent. */
  | { kind: "keep_not_sent_prompt"; id: string; text: string; attachments?: AcpAttachment[]; reason?: string }
  /** Removes a Not sent or Not confirmed row. A Not confirmed prompt's server row still shows if it lands. */
  /** `attempt`: the `promptSeq` of the row whose Dismiss was clicked, unset for a row only this browser has.
   *  `browserLabel`: set when that row showed this browser's label, as `ActivityRow.browserLabel`. */
  | {
      kind: "dismiss_labelled_prompt";
      id: string;
      attempt: number | undefined;
      browserLabel?: number | null;
      /** Put back: the attempt's server row goes too, labelled or not. */
      remove?: true;
    }
  | {
      kind: "error";
      message: string;
      target?: NonNullable<AcpState["interactionError"]>["target"];
      owner?: string;
    }
  // A launch the daemon refused and kept the prompt for: shown through the startup banner.
  | { kind: "blocked_launch"; message: string; cause: StartupCause | null; promptId: string }
  /** The prompt's POST ended: a refused launch can no longer arrive for it. */
  | { kind: "prompt_answered"; promptId: string }
  // With `message`, clears that error only.
  | { kind: "clear_error"; message?: string; owner?: string }
  | { kind: "removal_unresolved"; id: string; unresolved: boolean }
  | { kind: "approval_resolved_locally"; nonce: string }
  | {
      kind: "elicitation_resolved_locally";
      nonce: string;
      resolution: ElicitationResolution;
    }
  | { kind: "lagged_resolved" }
  | { kind: "reset" }
  // The rows held are stale; control state is kept.
  | { kind: "drop_rows" }
  | { kind: "hydrate"; state: AcpState }
  | {
      kind: "enqueue_prompt";
      id: string;
      text: string;
      attachments?: PromptAttachmentInput[];
      submissionId?: string;
    }
  | { kind: "dequeue_prompt"; id: string }
  | { kind: "edit_queued_prompt"; id: string; text: string }
  | { kind: "clear_queue"; ids: ReadonlySet<string>; keepPending?: boolean }
  | { kind: "defer_queue_posts"; ids: ReadonlySet<string>; defer: boolean }
  | {
      kind: "hydrate_server_queue";
      rows: ServerQueuedPrompt[];
      queueAtRead: QueuedPrompt[];
    }
  | { kind: "confirm_queued_prompt"; id: string; text?: string }
  | { kind: "dismiss_primer" }
  /** `retriedError` marks a Retry from the startup error banner, which replaces the banner with the startup line. */
  | { kind: "restart_started"; epoch: number; retriedError?: string }
  | { kind: "retry_stopped"; epoch: number; cancelled?: true }
  | { kind: "retry_pending_restore"; epoch: number; retriedError: string }
  | {
      kind: "restart_failed";
      epoch: number;
      message: string;
      code?: string;
    }
  | { kind: "dismiss_compaction_reminder" }
  | { kind: "dismiss_rejected_prompt"; id: string }
  | { kind: "dismiss_mode_switch_failed" }
  | { kind: "dismiss_session_notice"; id: string }
  | { kind: "set_pending_config_option"; configId: string; value: string }
  | { kind: "clear_pending_config_option" }
  // Only clears when still matching, so a stale failed request can't wipe a newer click.
  | {
      kind: "clear_pending_config_option_if_match";
      configId: string;
      value: string;
    }
  | { kind: "dismiss_config_option_switch_failed" };

export type ApprovalResolveOutcome = { kind: "resolved" } | { kind: "error"; message: string };

/** A 2xx, or a 404 naming this nonce (already resolved server-side), clears the card; anything else is an error. */
export function classifyResolveResponse(
  target: "approval" | "elicitation",
  ok: boolean,
  status: number,
  detail: string,
  nonce: string,
): ApprovalResolveOutcome {
  if (ok) return { kind: "resolved" };
  if (status === 404 && detail.toLowerCase().includes(`no pending ${target}`) && detail.includes(nonce)) {
    return { kind: "resolved" };
  }
  const noun = target === "approval" ? "approval" : "question";
  return {
    kind: "error",
    message: `Could not resolve ${noun} (${status}). ${detail}`.trim(),
  };
}

export function toActivityRows(rows: readonly TranscriptRow[], sessionId: string): ActivityRow[] {
  return rows.filter(webRendersServerRow).map((r) => transcriptRowToActivity(r, sessionId));
}

function settleInflightPrompt(state: AcpState, id: string): AcpState {
  const inflightPromptIds = state.inflightPromptIds.filter((p) => p !== id);
  if (inflightPromptIds.length === state.inflightPromptIds.length) return state;
  return {
    ...state,
    inflightPromptIds,
    turnActive: deriveTurnActive({
      serverTurnActive: state.serverTurnActive,
      inflightPromptIds,
    }),
  };
}

// A dropped Not confirmed row's receipt message, unless a queue row explains the outcome.
function receiptError(state: AcpState, o: ActivityRow): AcpState["interactionError"] {
  return o.unconfirmedMessage && !state.queuedPrompts.some((q) => q.id === o.id)
    ? { message: o.unconfirmedMessage, promptId: o.id }
    : state.interactionError;
}

/** Drops a strip error its prompt's server row now says as a label. */
function settleLabels(state: AcpState): AcpState {
  const id = state.interactionError?.promptId;
  return id && state.activity.some((r) => isLabelled(r) && (r.id === id || r.mergedPromptIds?.includes(id)))
    ? { ...state, interactionError: null }
    : state;
}

/**
 * Drop overlay rows whose same-id server row has landed in `activity`, but for a Not sent one the Daemon doesn't label
 * (`landedNotSent`). A dropped Not confirmed row that carries a receipt message raises it, unless a queue row explains
 * the outcome.
 */
function pruneOptimisticRows(state: AcpState): AcpState {
  if (state.optimisticRows.length === 0) return state;
  const server = new Map(state.activity.map((r) => [r.id, r]));
  let changed = false;
  let interactionError = state.interactionError;
  const kept: ActivityRow[] = [];
  for (const o of state.optimisticRows) {
    const row = server.get(o.id);
    const held = row ? landedNotSent(o, row, state.lastSeq) : o;
    if (held) kept.push(held);
    if (held !== o) changed = true;
    if (!held) {
      interactionError = receiptError({ ...state, interactionError }, o);
    }
  }
  return changed ? { ...state, optimisticRows: kept, interactionError } : state;
}

// A server prompt row proves the daemon has the prompt, so its own and merged ids stop being pending
// even when the live event that would have settled them was missed.
function settleServerPrompts(state: AcpState, rows: readonly ActivityRow[]): AcpState {
  if (state.optimisticRows.length === 0 && state.inflightPromptIds.length === 0) return state;
  const serverIds = new Set(
    rows.flatMap((r) => (r.kind === "user_prompt" ? [r.id, ...(r.mergedPromptIds ?? [])] : [])),
  );
  return retireQueuedOptimistics(state, serverIds);
}

function withServerRows(state: AcpState, activity: ActivityRow[]): AcpState {
  return settleLabels(settleServerPrompts(pruneOptimisticRows({ ...state, activity }), activity));
}

function mapQueued(state: AcpState, id: string, update: (q: QueuedPrompt) => QueuedPrompt): AcpState {
  return {
    ...state,
    queuedPrompts: state.queuedPrompts.map((q) => (q.id === id ? update(q) : q)),
  };
}

// The prompt now lives only in the queue; a leftover overlay row would duplicate its resend.
function rollbackOptimisticPrompt(state: AcpState, id: string): AcpState {
  const idx = state.optimisticRows.findIndex((r) => r.id === id);
  if (idx === -1) return settleInflightPrompt(state, id);
  const optimisticRows = state.optimisticRows.slice(0, idx).concat(state.optimisticRows.slice(idx + 1));
  return settleInflightPrompt({ ...state, optimisticRows }, id);
}

// A queue row proves the daemon accepted the prompt even when the POST response never reached this tab.
// Absence proves nothing (it may have been dispatched), so rows are only ever retired on a match.
function retireQueuedOptimistics(state: AcpState, serverIds: ReadonlySet<string>): AcpState {
  const queued = state.inflightPromptIds
    .concat(state.optimisticRows.filter((r) => !r.notSent).map((r) => r.id))
    .filter((id) => serverIds.has(id));
  // Merged ids never reach pruneOptimisticRows, so a retired Not confirmed row raises its message here.
  const interactionError = state.optimisticRows
    .filter((r) => r.unconfirmed && queued.includes(r.id))
    .reduce((e, r) => (e === state.interactionError ? receiptError(state, r) : e), state.interactionError);
  const next = queued.reduce(rollbackOptimisticPrompt, state);
  return interactionError === state.interactionError ? next : { ...next, interactionError };
}

// Keeps local attachment bytes for rows queued here, builds metadata-only views for the rest,
// and keeps optimistic rows whose enqueue POST has not landed yet.
function hydrateServerQueue(state: AcpState, serverRows: ServerQueuedPrompt[]): AcpState {
  const rows = Array.isArray(serverRows) ? serverRows : [];
  const serverIds = new Set(rows.map((r) => r.id));
  const localById = new Map(state.queuedPrompts.map((q) => [q.id, q]));
  const merged: QueuedPrompt[] = rows.map((r) => {
    const local = localById.get(r.id);
    const pendingEdit = !r.held && local?.pendingEdit && local.text !== r.text ? local.text : undefined;
    const attachments: PromptAttachmentInput[] | undefined = local?.attachments?.length
      ? local.attachments
      : r.attachments && r.attachments.length > 0
        ? r.attachments.map((a) => ({
            kind: a.kind,
            mimeType: a.mime_type,
            name: a.name ?? undefined,
            dataB64: "",
          }))
        : undefined;
    return {
      id: r.id,
      text: pendingEdit ?? r.text,
      queuedAt: r.created_at || local?.queuedAt || new Date().toISOString(),
      ...(r.held ? { held: true } : {}),
      ...(attachments ? { attachments } : {}),
      ...(pendingEdit !== undefined ? { pending: true, pendingEdit: true } : {}),
    };
  });
  const stillPending = state.queuedPrompts.filter((q) => q.pending && !serverIds.has(q.id));
  return retireQueuedOptimistics({ ...state, queuedPrompts: merged.concat(stillPending) }, serverIds);
}

/** The row a prompt sent now follows: the transcript's last, null for an empty one, unset before any history loaded. */
function sentAfter(state: AcpState): string | null | undefined {
  return state.activity.at(-1)?.id ?? (state.lastSeq > 0 ? null : undefined);
}

/** A labelled prompt row placed after the transcript's last row. */
function labelledPrompt(
  state: AcpState,
  send: { id: string; text: string; attachments?: AcpAttachment[]; reason?: string },
  mark: { notSent: true } | { unconfirmed: true; unconfirmedMessage?: string },
): ActivityRow {
  return {
    id: send.id,
    kind: "user_prompt",
    text: send.text,
    attachments: send.attachments && send.attachments.length > 0 ? send.attachments : undefined,
    at: new Date().toISOString(),
    afterId: sentAfter(state),
    ...mark,
    ...(send.reason ? { sendFailure: send.reason } : {}),
  };
}

const failedHandoffsIn = (frames: readonly AcpFrame[]) =>
  frames.flatMap(({ event }) =>
    typeof event === "object" && "PromptHandoffFailed" in event ? [event.PromptHandoffFailed] : [],
  );

function labelFailedHandoffs(state: AcpState, received: FailedHandoff[]): AcpState {
  // A reconnect replays the last events again.
  const unseen = received.filter(
    ({ row_id, failure }) =>
      !state.failedHandoffs.some((f) => f.row_id === row_id && f.failure.attempt === failure.attempt),
  );
  if (unseen.length > 0) state = { ...state, failedHandoffs: state.failedHandoffs.concat(unseen) };
  const activity = state.failedHandoffs.reduce(labelFailedHandoff, state.activity);
  return activity === state.activity ? state : settleLabels(pruneOptimisticRows({ ...state, activity }));
}

/** Only the HTTP cancellation of this Retry, never an AgentStartupError or another refusal. */
export function cancelledRetry(state: AcpState): boolean {
  return (
    !state.restartInFlight &&
    state.retriedError !== null &&
    state.startupError !== null &&
    state.startupRefusalCode === "spawn_cancelled"
  );
}

/** A polled Stop cannot retire a live or pending Native constructor. */
export function canRetireRetry(state: AcpState): boolean {
  return (
    !nativeInputAvailable(state) &&
    state.connectionUnavailable === null &&
    !(state.promptWakeEligible && state.establishmentRevision !== null)
  );
}

function noteWithdrawals(state: AcpState, withdrawn: readonly (readonly [string, number])[]): AcpState {
  if (withdrawn.length === 0) return state;
  const withdrawnNotices = { ...state.withdrawnNotices };
  for (const [id, seq] of withdrawn) withdrawnNotices[id] = Math.max(seq, withdrawnNotices[id] ?? 0);
  return { ...state, withdrawnNotices };
}

const withdrawalsIn = (frames: readonly AcpFrame[]) =>
  frames.flatMap(({ seq, event }) =>
    typeof event === "object" && "SessionNotice" in event && !event.SessionNotice.title
      ? [[`notice-${event.SessionNotice.key ?? seq}`, seq] as const]
      : [],
  );

/** `rows`, read when the log ended at `head`, without those withdrawn since. */
const notWithdrawn = (state: AcpState, rows: ActivityRow[], head = Infinity) =>
  rows.filter((r) => (state.withdrawnNotices[r.id] ?? 0) <= head);

export function reducer(state: AcpState, action: Action): AcpState {
  switch (action.kind) {
    case "frame": {
      state = noteWithdrawals(state, withdrawalsIn([action.frame]));
      const failed = failedHandoffsIn([action.frame]);
      const next = applyEvent(state, action.frame);
      return failed.length > 0 ? labelFailedHandoffs(next, failed) : next;
    }
    case "reduced_state":
      return applyReducedState(state, action.state, action.unchanged, action.seq);
    case "native_authority_pending":
      return revokeNativeAuthority(state);
    case "frames": {
      state = noteWithdrawals(state, withdrawalsIn(action.frames));
      // Frames feed control state; the transcript comes from the server-folded rows.
      let next = action.frames.reduce(applyEvent, state);
      // Frames without rows catch control state up below rows that already reflect them.
      if (!action.rows) next = { ...next, activity: state.activity };
      if (action.rows && action.rows.length > 0)
        next = withServerRows(next, mergeServerRows(next.activity, notWithdrawn(state, action.rows, action.head)));
      next = labelFailedHandoffs(next, failedHandoffsIn(action.frames));
      if (action.oldestSeq != null && state.oldestSeq === 0) return { ...next, oldestSeq: action.oldestSeq };
      return next;
    }
    case "prepend": {
      // Older history only adds rows; control state is not a pure fold and must not be touched.
      const next = { ...state, oldestSeq: action.oldestSeq };
      const rows = notWithdrawn(state, action.rows, action.head);
      if (rows.length === 0) return next;
      return labelFailedHandoffs(withServerRows(next, mergePrependedActivity(rows, state.activity)), []);
    }
    case "reset":
      // A new history: a Not sent, Not confirmed or pending queue row may be the only copy of its prompt, so it stays.
      return {
        ...emptyAcpState(),
        optimisticRows: state.optimisticRows.filter((r) => r.notSent || r.unconfirmed),
        dismissedLabels: state.dismissedLabels,
        queuedPrompts: state.queuedPrompts.filter((q) => q.pending),
        // Their DELETEs are still in flight, and edits stay refused until each settles.
        unresolvedRemovals: state.unresolvedRemovals,
      };
    case "drop_rows":
      return { ...state, activity: [], oldestSeq: 0 };
    case "transcript_snapshot": {
      const { head, keepExisting, withdrawn = [] } = action;
      const rows = notWithdrawn(state, action.rows, head);
      // One the snapshot shows again is live at its head.
      const gone = withdrawn.filter((id) => !rows.some((r) => r.id === id));
      if (head !== undefined)
        state = noteWithdrawals(
          state,
          gone.map((id) => [id, head] as const),
        );
      // A held row the snapshot also has at the same time is the live one, and stays.
      const stale = (r: ActivityRow) =>
        withdrawn.includes(r.id) && !rows.some((live) => live.id === r.id && live.at === r.at);
      const held =
        withdrawn.length > 0 && !keepExisting ? { ...state, activity: state.activity.filter((r) => !stale(r)) } : state;
      if (rows.length === 0) return held;
      return withServerRows(held, mergeSnapshotRows(held.activity, rows, keepExisting));
    }
    case "transcript_append":
      return withServerRows(state, mergeServerRows(state.activity, [action.row]));
    case "transcript_patch":
      return withServerRows(state, patchServerRow(state.activity, action.row));
    case "transcript_remove": {
      const activity = state.activity.filter((r) => r.id !== action.id);
      return activity.length === state.activity.length ? state : { ...state, activity };
    }
    case "handshake": {
      // A recent-first open skips the seq-0 handshake; backfill only fields still at their default.
      const hs = reduceFrames(action.frames);
      return {
        ...state,
        agent: state.agent ?? hs.agent,
        model: state.model ?? hs.model,
        mode: state.mode !== "Default" ? state.mode : hs.mode,
        promptCapabilities: state.promptCapabilities ?? hs.promptCapabilities,
        availableModes: state.availableModes.length > 0 ? state.availableModes : hs.availableModes,
        currentModeId: state.currentModeId ?? hs.currentModeId,
        availableCommands: state.availableCommands.length > 0 ? state.availableCommands : hs.availableCommands,
        configOptions: state.configOptions.length > 0 ? state.configOptions : hs.configOptions,
      };
    }
    case "lagged":
      return { ...state, lagged: true };
    case "lagged_resolved":
      return { ...state, lagged: false };
    case "error": {
      const target = action.target;
      if (
        (target?.kind === "approval" && !state.pendingApprovals.some(({ nonce }) => nonce === target.nonce)) ||
        (target?.kind === "elicitation" && !state.pendingElicitations.some(({ nonce }) => nonce === target.nonce))
      ) {
        return state;
      }
      return {
        ...state,
        interactionError: { message: action.message, target, ...(action.owner ? { owner: action.owner } : {}) },
      };
    }
    case "blocked_launch": {
      // A recovery event that landed while the refused response was in flight outranks it.
      const { [action.promptId]: sentAt, ...promptRecoveries } = state.promptRecoveries;
      if (sentAt !== undefined && sentAt !== state.startupRecoveries) return { ...state, promptRecoveries };
      return {
        ...state,
        promptRecoveries,
        startupError: action.message,
        startupCause: action.cause,
        startupRefusalCode: undefined,
      };
    }
    case "prompt_answered": {
      if (!(action.promptId in state.promptRecoveries)) return state;
      const { [action.promptId]: _answered, ...promptRecoveries } = state.promptRecoveries;
      return { ...state, promptRecoveries };
    }
    case "clear_error":
      if (action.message !== undefined && state.interactionError?.message !== action.message) return state;
      if (action.owner !== undefined && state.interactionError?.owner !== action.owner) return state;
      return state.interactionError
        ? { ...state, interactionError: null }
        : { ...state, lastError: null, lastErrorEvidence: null };
    case "approval_resolved_locally": {
      // Don't wait for the broadcast, which the seq dedupe can swallow (#1821).
      const pendingApprovals = state.pendingApprovals.filter((a) => a.nonce !== action.nonce);
      return {
        ...state,
        interactionError:
          state.interactionError?.target?.kind === "approval" && state.interactionError.target.nonce === action.nonce
            ? null
            : state.interactionError,
        pendingApprovals,
        originalDecisionNonces: state.originalDecisionNonces.filter((nonce) => nonce !== action.nonce),
        locallyResolved: [...state.locallyResolved, action.nonce],
      };
    }
    case "elicitation_resolved_locally": {
      const card = state.pendingElicitations.find((e) => e.nonce === action.nonce);
      const pendingElicitations = state.pendingElicitations.filter((e) => e.nonce !== action.nonce);
      const answers =
        card && action.resolution.action === "accept" ? summarizeAnswers(card, action.resolution.answers) : [];
      return {
        ...state,
        interactionError:
          state.interactionError?.target?.kind === "elicitation" && state.interactionError.target.nonce === action.nonce
            ? null
            : state.interactionError,
        pendingElicitations,
        originalDecisionNonces: state.originalDecisionNonces.filter((nonce) => nonce !== action.nonce),
        locallyResolved: [...state.locallyResolved, action.nonce],
        optimisticRows: appendElicitationAnswerRow(state.optimisticRows, action.nonce, answers),
      };
    }
    case "hydrate":
      return action.state;
    case "user_prompt": {
      // Overlay row keyed by the POSTed prompt_id; the server's same-id row replaces it.
      const id = action.id ?? `user-opt-${Date.now()}-${state.optimisticRows.length}`;
      const row: ActivityRow = {
        id,
        kind: "user_prompt",
        text: action.text,
        attachments: action.attachments && action.attachments.length > 0 ? action.attachments : undefined,
        at: new Date().toISOString(),
        afterId: sentAfter(state),
      };
      return {
        ...state,
        optimisticRows: state.optimisticRows.concat(row),
        promptRecoveries: { ...state.promptRecoveries, [id]: state.startupRecoveries },
        ...(!action.keepErrors && {
          startupError: null,
          startupCause: null,
          startupRefusalCode: undefined,
          // A Retry still running keeps its line.
          retriedError: state.restartInFlight ? state.retriedError : null,
          restartFailure: null,
          interactionError: state.interactionError?.target ? state.interactionError : null,
        }),
        inflightPromptIds: state.inflightPromptIds.includes(id)
          ? state.inflightPromptIds
          : state.inflightPromptIds.concat(id),
        promptSeq: state.promptSeq + 1,
        turnActive: nativeInputAvailable(state) || state.serverTurnActive,
      };
    }
    case "prompt_send_rejected":
      // The overlay row stays so the user sees what they tried to send.
      return settleInflightPrompt({ ...state, inFlightTool: null }, action.id);
    case "settle_inflight_prompt":
      return settleInflightPrompt(state, action.id);
    case "rollback_optimistic_prompt":
      return rollbackOptimisticPrompt(state, action.id);
    case "keep_not_sent_prompt":
      return {
        ...state,
        optimisticRows: state.optimisticRows.concat(labelledPrompt(state, action, { notSent: true })),
      };
    case "dismiss_labelled_prompt":
      return {
        ...state,
        // Only the attempt shown: a retry that failed before the click applied keeps its label.
        optimisticRows: state.optimisticRows.filter(
          (r) =>
            r.id !== action.id ||
            (!r.notSent && !r.unconfirmed) ||
            (action.browserLabel !== undefined
              ? (r.promptSeq ?? null) !== action.browserLabel
              : action.attempt !== undefined && r.promptSeq !== undefined && r.promptSeq > action.attempt),
        ),
        dismissedLabels: state.dismissedLabels.concat(
          state.activity
            .filter(
              (r) =>
                r.id === action.id &&
                // A server row cached before the upgrade has no seq; a later attempt would carry one.
                (action.attempt !== undefined
                  ? r.promptSeq === action.attempt
                  : action.remove === true && r.promptSeq === undefined && action.browserLabel != null),
            )
            .flatMap((r) => [...(isLabelled(r) ? [handoffKey(r)] : []), ...(action.remove ? [putBackKey(r)] : [])]),
        ),
      };
    case "mark_prompt_not_sent":
    case "mark_prompt_unconfirmed": {
      const mark =
        action.kind === "mark_prompt_not_sent"
          ? { notSent: true as const }
          : {
              unconfirmed: true as const,
              ...(action.message ? { unconfirmedMessage: action.message } : {}),
            };
      let optimisticRows = state.optimisticRows;
      let interactionError = state.interactionError;
      if (optimisticRows.some((r) => r.id === action.id))
        optimisticRows = optimisticRows.map((r) =>
          r.id === action.id ? { ...r, ...mark, ...(action.reason ? { sendFailure: action.reason } : {}) } : r,
        );
      // Gone from the view's cache meanwhile. A landed server row needs none: the Daemon labels it.
      else if (
        !state.activity.some(
          (r) => r.kind === "user_prompt" && (r.id === action.id || r.mergedPromptIds?.includes(action.id)),
        )
      )
        optimisticRows = optimisticRows.concat(labelledPrompt(state, action, mark));
      else if (action.message) interactionError = { message: action.message, promptId: action.id };
      return settleLabels(settleInflightPrompt({ ...state, optimisticRows, interactionError }, action.id));
    }
    case "unsent_prompt_restored": {
      const next = rollbackOptimisticPrompt(state, action.id);
      if (!action.message) return next;
      return settleLabels({ ...next, interactionError: { message: action.message, promptId: action.id } });
    }
    case "enqueue_prompt": {
      const alreadyQueued = state.queuedPrompts.some((q) => q.id === action.id);
      if (action.submissionId !== undefined) {
        const stillOptimistic = state.optimisticRows.some((row) => row.id === action.submissionId);
        state = rollbackOptimisticPrompt(state, action.submissionId);
        // A list may have confirmed the submission before Clear removed its row.
        if (!stillOptimistic && !alreadyQueued) return state;
      }
      // A late POST response can land after hydration already added the row: keep its server text and
      // order, but restore the local bytes hydration could only see as metadata.
      if (alreadyQueued) {
        const attachments = action.attachments;
        return attachments && attachments.length > 0
          ? mapQueued(state, action.id, (q) => ({ ...q, attachments }))
          : state;
      }
      const entry: QueuedPrompt = {
        id: action.id,
        text: action.text,
        queuedAt: new Date().toISOString(),
        pending: true,
        ...(action.attachments && action.attachments.length > 0 ? { attachments: action.attachments } : {}),
      };
      return { ...state, queuedPrompts: state.queuedPrompts.concat(entry) };
    }
    case "dequeue_prompt":
      // Even an already-removed row gets a new queue snapshot: the final
      // acknowledgement must fence reads begun during optimistic delivery.
      return {
        ...state,
        queuedPrompts: state.queuedPrompts.filter((q) => q.id !== action.id),
      };
    case "edit_queued_prompt":
      return mapQueued(state, action.id, (q) => ({
        ...q,
        text: action.text,
        ...(q.pending && q.text !== action.text ? { pendingEdit: true } : {}),
      }));
    case "clear_queue":
      return {
        ...state,
        queuedPrompts: state.queuedPrompts.filter((q) => !action.ids.has(q.id) || (action.keepPending && q.pending)),
      };
    case "defer_queue_posts":
      return {
        ...state,
        queuedPrompts: state.queuedPrompts.map((q) =>
          q.pending && action.ids.has(q.id) ? { ...q, clearPending: action.defer || undefined } : q,
        ),
      };
    case "removal_unresolved": {
      const rest = state.unresolvedRemovals.filter((id) => id !== action.id);
      return { ...state, unresolvedRemovals: action.unresolved ? [...rest, action.id] : rest };
    }
    case "hydrate_server_queue":
      return state.queuedPrompts === action.queueAtRead ? hydrateServerQueue(state, action.rows) : state;
    case "confirm_queued_prompt":
      return mapQueued(state, action.id, (q) => {
        if (action.text !== undefined && (!q.pending || q.text !== action.text)) return q;
        const confirmed = { ...q, pending: false };
        delete confirmed.pendingEdit;
        return confirmed;
      });
    case "dismiss_primer":
      return { ...state, contextPrimerAvailable: null };
    case "restart_started":
      // The restart already ended when `epoch` moved on; its replacement's stops are real.
      if (action.epoch !== state.restartEpoch) return state;
      // The stop this restart caused may already be applied; it isn't the Worker stopping.
      return {
        ...state,
        workerStopped: false,
        workerRestarting: false,
        restartInFlight: true,
        restartFailure: null,
        restartFailedStart: false,
        ...(action.retriedError !== undefined && {
          startupError: null,
          startupCause: null,
          startupRefusalCode: undefined,
          retriedError: action.retriedError,
        }),
      };
    case "retry_stopped":
      if (action.epoch !== state.restartEpoch || state.retriedError === null || !canRetireRetry(state)) return state;
      if (action.cancelled ? !cancelledRetry(state) : !state.restartInFlight) return state;
      return {
        ...state,
        ...(action.cancelled && {
          startupError: null,
          startupCause: null,
          startupRefusalCode: undefined,
          restartFailedStart: false,
        }),
        workerStopped: true,
        workerRestarting: false,
        restartInFlight: false,
        restartEpoch: state.restartEpoch + 1,
        restartFailure: null,
        retriedError: null,
      };
    case "retry_pending_restore":
      if (
        state.restartEpoch !== action.epoch ||
        state.restartInFlight ||
        state.retriedError !== null ||
        state.startupError !== null ||
        state.workerStopped ||
        state.nativeSnapshotSeq === null ||
        nativeInputAvailable(state) ||
        state.connectionUnavailable !== null ||
        !state.promptWakeEligible ||
        state.establishmentRevision === null
      )
        return state;
      // A newer fenced current receipt proves our local retirement was premature.
      // Keep the bumped epoch: acknowledgements from the retired Retry stay stale.
      return { ...state, restartInFlight: true, retriedError: action.retriedError };
    case "restart_failed":
      // Only a startup error that ended this restart can claim its late failure.
      if (action.epoch !== state.restartEpoch)
        return action.epoch + 1 === state.restartEpoch && state.startupError !== null && state.retriedError === null
          ? { ...state, restartFailedStart: true }
          : state;
      // A refused Retry fails like the start it retried.
      if (state.retriedError !== null)
        return {
          ...state,
          restartInFlight: false,
          restartEpoch: state.restartEpoch + 1,
          startupError: action.message,
          startupRefusalCode: action.code,
        };
      return { ...state, restartFailure: action.message };
    case "dismiss_compaction_reminder":
      return { ...state, compactionReminderDismissed: state.sessionUsage };
    case "dismiss_rejected_prompt":
      return {
        ...state,
        rejectedPrompts: state.rejectedPrompts.filter((r) => r.id !== action.id),
      };
    case "dismiss_mode_switch_failed":
      return { ...state, modeSwitchFailed: null };
    case "dismiss_session_notice":
      // Recorded rather than removed: the daemon's list is shared, and the next
      // snapshot would otherwise bring the notice back.
      return state.dismissedNoticeIds.includes(action.id)
        ? state
        : {
            ...state,
            dismissedNoticeIds: [...state.dismissedNoticeIds, action.id],
          };
    case "set_pending_config_option":
      return {
        ...state,
        pendingConfigOption: { configId: action.configId, value: action.value },
      };
    case "clear_pending_config_option":
      return { ...state, pendingConfigOption: null };
    case "clear_pending_config_option_if_match": {
      const pending = state.pendingConfigOption;
      const matches = pending?.configId === action.configId && pending?.value === action.value;
      return matches ? { ...state, pendingConfigOption: null } : state;
    }
    case "dismiss_config_option_switch_failed":
      return { ...state, configOptionSwitchFailed: null };
    default:
      return emptyAcpState();
  }
}

export function transcriptDeltaAction(delta: TranscriptDelta, sessionId: string): Action | null {
  if ("Append" in delta) {
    if (!webRendersServerRow(delta.Append)) return null;
    return {
      kind: "transcript_append",
      row: transcriptRowToActivity(delta.Append, sessionId),
    };
  }
  if ("Patch" in delta) {
    if (!webRendersServerRow(delta.Patch.row)) return null;
    return {
      kind: "transcript_patch",
      row: transcriptRowToActivity(delta.Patch.row, sessionId),
    };
  }
  if ("Remove" in delta) return { kind: "transcript_remove", id: delta.Remove };
  return null;
}
