// Bridges the ACP session store (useAcpSession) to assistant-ui's external-store
// runtime. assistant-ui renders the thread; we own the data and the actions.

import {
  AssistantRuntimeProvider,
  useExternalStoreRuntime,
  type ExternalStoreAdapter,
  type ThreadMessageLike,
} from "@assistant-ui/react";
import {
  type RefObject,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
  type SetStateAction,
} from "react";

import { type PromptSendOutcome, reserveSendPlace, type SendPlace, useAcpSession } from "../../hooks/useAcpSession";
import type { SessionStopAttempt } from "../../hooks/useSessions";
import type { RuntimeCursor } from "../../lib/api";
import { useHistoryWindow } from "../../hooks/useHistoryWindow";
import {
  attachmentWritesSettled,
  clearSentAttachments as clearStoredSentAttachments,
  clearSentDraft,
  exclusiveRestore,
  getDraft,
  getDraftAttachments,
  getScheduleAttempt,
  hasDraftAttachments,
  setDraft,
  subscribeDrafts,
  notifyAttachmentRestoreFailure,
  setDraftAttachments,
} from "../../lib/acpDrafts";
import { nextRevision, type Revision } from "../../lib/attachmentStore";
import { kindSupported, MAX_ATTACHMENTS } from "./composerInput";
import { claimComposer, type ComposerField, composerAcceptingRestore } from "./composerField";
import { isVisiblyBusy, nativeInputAvailable } from "../../lib/acpTypes";
import type {
  AcpState,
  ApprovalDecision,
  ElicitationResolution,
  PromptAttachmentInput,
  RejectedPrompt,
} from "../../lib/acpTypes";
import { useAcpPrefs } from "../../lib/acpPrefs";
import { useAgentProfile } from "../../lib/agentProfileContext";
import { canOfferEarlier, earlierAction } from "../../lib/historyScroll";
import { loadStoredAttachment, WRITE_RECEIPT_DEADLINE_MS } from "../../lib/api";
import { reportError, reportInfo } from "../../lib/toastBus";
import { activityToThreadMessages, clearFoldGeneration } from "./activityMessages";
import { withOptimisticRows, withoutDismissedLabels, withoutPutBack } from "./optimisticRows";
import { useCancelEscalation } from "./useCancelEscalation";

type Session = ReturnType<typeof useAcpSession>;

interface Props {
  sessionId: string;
  /** Parks the queue drain while the reconciler resumes the worker. */
  acpWorkerState?: "absent" | "resuming" | "running" | "stopping";
  sessionStopped?: boolean;
  sessionGeneration?: number;
  sessionCursor?: RuntimeCursor;
  sessionRuntimeEpoch?: string | null;
  sessionStopAttempt?: SessionStopAttempt;
  /** Snoozed sessions auto-wake on send; archived ones refuse it. */
  archivedAt?: string | null;
  snoozedUntil?: string | null;
  /** The session list's `queued_count`, so a queue changed elsewhere is re-listed. */
  queuedCount?: number;
  /** Render rows before the latest `/clear` instead of folding them. */
  showClearedTurns?: boolean;
  children: (ctx: AcpContext) => ReactNode;
}

export interface AcpContext {
  state: AcpState;
  status: Session["status"];
  hasEverOpened: boolean;
  /** A replay delivered events while the socket was down. */
  replayedWhileDown: boolean;
  /** The current connection has delivered its first authoritative state snapshot. */
  snapshotSeen: boolean;
  /** The auto-reconnect backoff is armed between a close and the next dial. */
  reconnecting: boolean;
  retryCount: number;
  maxRetries: number;
  manualReconnect: () => void;
  resolveApproval: (nonce: string, decision: ApprovalDecision, optionId?: string) => Promise<void>;
  resolveElicitation: (nonce: string, resolution: ElicitationResolution) => Promise<void>;
  /** Any send but Send again; it cancels an Edit still reading its files. */
  sendPrompt: (text: string, attachments?: PromptAttachmentInput[]) => Promise<PromptSendOutcome>;
  /** The messages Send again holds a place in the send order for. */
  resending: readonly string[];
  /** A send from the composer would wait behind an earlier one: a Send again here, or a hold a reload restored. */
  sendsHeld: boolean;
  /** This Session's composer field, so a send that comes back unsent refills only its own Session's field. */
  composerFieldRef: RefObject<ComposerField | null>;
  queueClearState: Session["queueClearState"];
  resumeAfterClear: () => void;
  retryRejectedPrompt: (prompt: RejectedPrompt) => Promise<void>;
  /** The composer's Stop, escalating a cancel the Agent ignores. */
  stopTurn: () => void;
  canForceEndTurn: boolean;
  /** Staged for the next send; owned here so assistant-ui's `onNew` can send them. */
  pendingAttachments: PromptAttachmentInput[];
  setPendingAttachments: React.Dispatch<React.SetStateAction<PromptAttachmentInput[]>>;
  clearSentAttachments: () => void;
  forceEndTurn: () => Promise<void>;
  cancelSubagent: (childId: string) => Promise<void>;
  lastActivityRef: Session["lastActivityRef"];
  dismissError: () => void;
  dismissPrimer: () => void;
  /** After this dashboard's restart of a start in progress succeeds. */
  markRestartStarted: (epoch: number, retriedError?: string) => void;
  /** After this dashboard's restart fails once it has stopped the Worker. */
  markRestartFailed: (epoch: number, message: string, code?: string) => void;
  dismissCompactionReminder: () => void;
  removeQueuedPrompt: (id: string) => void;
  editQueuedPrompt: Session["editQueuedPrompt"];
  clearQueue: Session["clearQueue"];
  sendQueuedNow: Session["sendQueuedNow"];
  canSendQueuedNow: boolean;
  sendNowInterruptsTurn: boolean;
  dismissRejectedPrompt: (id: string) => void;
  /** Removes a Not sent or Not confirmed row and its stored copy. */
  dismissLabelledPrompt: (id: string, attempt: number | undefined, browserLabel?: number | null) => void;
  /** Moves a Not sent row back into an empty composer; "busy" leaves the composer and the row as they are. */
  putBackLabelledPrompt: (
    id: string,
    attempt: number | undefined,
    browserLabel?: number | null,
    onFree?: () => void,
  ) => "put" | "busy";
  /** Loads a sent prompt's text and files into an empty composer, sending nothing; "busy" as Put back. */
  editPrompt: (id: string, onFree: () => void) => "put" | "busy";
  /** Sends a sent prompt again with its files, refusing when any can't be reloaded. */
  resendPrompt: (id: string) => void;
  dismissModeSwitchFailed: () => void;
  dismissSessionNotice: (id: string) => void;
  setConfigOption: (configId: string, value: string) => Promise<void>;
  dismissConfigOptionSwitchFailed: () => void;
  /** Older rows exist above the window, loaded or still on the server. */
  canLoadEarlierHistory: boolean;
  /** Reveal loaded older rows first, then fetch the next page. */
  loadEarlierHistory: () => void;
  loadingEarlierHistory: boolean;
}

const identityMessage: ExternalStoreAdapter<ThreadMessageLike>["convertMessage"] = (m) => m;

const NOT_LOADED =
  "The message wasn't loaded for editing, because the message box was used or another message was sent first. Empty the box, then choose Edit and send again.";

/** Owns the external store so a new `key` builds a fresh runtime. A `/clear`
 *  shortens a kept message's parts, and assistant-ui's store would otherwise read
 *  a stale part index and crash the view (assistant-ui#5708). */
function RuntimeHost({ adapter, children }: { adapter: ExternalStoreAdapter<ThreadMessageLike>; children: ReactNode }) {
  const runtime = useExternalStoreRuntime<ThreadMessageLike>(adapter);
  return <AssistantRuntimeProvider runtime={runtime}>{children}</AssistantRuntimeProvider>;
}

/** Staged attachments persisted per session. The ref is the source of truth for `onNew`
 *  and for functional updates, so persistence happens in the setter instead of an effect. */
function usePendingAttachments(sessionId: string) {
  const [pendingAttachments, setState] = useState<PromptAttachmentInput[]>([]);
  const pendingAttachmentsRef = useRef<PromptAttachmentInput[]>(pendingAttachments);
  // The view remounts per session. Writes wait for the async restore so the empty initial
  // state cannot delete the stored draft.
  const hydratedRef = useRef(false);
  const setPendingAttachments = useCallback(
    (action: SetStateAction<PromptAttachmentInput[]>, sentAt?: Revision) => {
      const next = typeof action === "function" ? action(pendingAttachmentsRef.current) : action;
      pendingAttachmentsRef.current = next;
      setState(next);
      return hydratedRef.current ? setDraftAttachments(sessionId, next, sentAt) : Promise.resolve(false);
    },
    [sessionId],
  );
  // Resets this tab's box; storage only loses the files if they are still this tab's.
  const clearSentAttachments = useCallback(() => {
    pendingAttachmentsRef.current = [];
    setState([]);
    if (hydratedRef.current) void clearStoredSentAttachments(sessionId);
  }, [sessionId]);
  useEffect(() => {
    let cancelled = false;
    void exclusiveRestore(sessionId, async () => {
      const stored = await getDraftAttachments(sessionId);
      // A failed read leaves the runtime unhydrated, so a staged attachment cannot overwrite
      // the draft that may still be intact in storage.
      if (stored === null) {
        if (!cancelled) notifyAttachmentRestoreFailure(sessionId);
        return;
      }
      // Anything staged while the read was in flight goes after the restored set, and near the
      // cap the older stored files yield.
      const staged = pendingAttachmentsRef.current;
      const merged =
        staged.length === 0 ? stored : stored.slice(0, Math.max(0, MAX_ATTACHMENTS - staged.length)).concat(staged);
      if (cancelled) {
        // Navigated away mid-read: still persist what was staged, but leave the shared state alone.
        if (staged.length > 0) void setDraftAttachments(sessionId, merged);
        return;
      }
      hydratedRef.current = true;
      pendingAttachmentsRef.current = merged;
      setState(merged);
      // Without staged files the merge is exactly what storage already holds.
      if (staged.length > 0) void setDraftAttachments(sessionId, merged);
    });
    return () => {
      cancelled = true;
    };
  }, [sessionId]);
  return { pendingAttachments, setPendingAttachments, clearSentAttachments, pendingAttachmentsRef, hydratedRef };
}

export function AcpRuntime({
  sessionId,
  acpWorkerState = "running",
  sessionStopped,
  sessionGeneration,
  sessionCursor,
  sessionRuntimeEpoch,
  sessionStopAttempt,
  archivedAt = null,
  snoozedUntil = null,
  queuedCount,
  showClearedTurns = false,
  children,
}: Props) {
  const acp = useAcpSession(
    sessionId,
    acpWorkerState,
    archivedAt,
    snoozedUntil,
    queuedCount,
    sessionStopped,
    sessionRuntimeEpoch,
    sessionStopAttempt,
    sessionGeneration,
    sessionCursor,
  );
  const agentProfile = useAgentProfile();
  const { pendingAttachments, setPendingAttachments, clearSentAttachments, pendingAttachmentsRef, hydratedRef } =
    usePendingAttachments(sessionId);
  const { onCancel: cancelNativeTurn, canForceEndTurn: canForceNativeTurn } = useCancelEscalation(
    sessionId,
    acp.state.promptSeq,
    acp.state.cancelling,
    acp.cancelPrompt,
    acp.forceEndTurn,
  );
  const hostOnly = acp.state.hostPromptIntent != null && !(acp.state.turnActive && nativeInputAvailable(acp.state));
  const onCancel = hostOnly
    ? async () => {
        await acp.cancelPrompt();
      }
    : cancelNativeTurn;
  const canForceEndTurn = !hostOnly && canForceNativeTurn;
  // Only the recent slice renders, so a long session does not block first paint.
  const { windowedActivity, canLoadEarlier, loadEarlier } = useHistoryWindow(
    sessionId,
    acp.state.activity,
    showClearedTurns,
  );
  const { loadOlder, hasMoreOlder, loadingOlder } = acp;
  const loadEarlierHistory = useCallback(() => {
    const action = earlierAction(canLoadEarlier, hasMoreOlder);
    if (action === "reveal") loadEarlier();
    else if (action === "fetch") void loadOlder();
  }, [canLoadEarlier, hasMoreOlder, loadEarlier, loadOlder]);

  const displayActivity = useMemo(
    () =>
      withoutPutBack(
        withOptimisticRows(
          acp.state.activity,
          withoutDismissedLabels(windowedActivity, acp.state.dismissedLabels),
          acp.state.optimisticRows,
          hasMoreOlder,
        ),
        acp.state.dismissedLabels,
      ),
    [windowedActivity, acp.state.dismissedLabels, acp.state.optimisticRows, acp.state.activity, hasMoreOlder],
  );

  // A send nothing kept goes back in the Session's composer on screen when it settles (after a reopen, another
  // runtime's) if that holds nothing; a Daemon-stored row stays, with the Daemon's label. Otherwise it stays in the
  // transcript, labelled Not sent: over newer text (here, or saved by another tab), a recalled message or staged files
  // (or files not loaded yet), and with no composer mounted, where only a stored draft could take it and nothing
  // confirms that write.
  const {
    sendPrompt: send,
    restoreUnsentPrompt,
    markPromptNotSent,
    keepNotSent,
    showSendFailure,
    dismissLabelledPrompt,
    removeLabelledPrompt,
  } = acp;
  const composerFieldRef = useRef<ComposerField | null>(null);
  useEffect(
    () =>
      claimComposer(sessionId, {
        field: composerFieldRef,
        attachments: pendingAttachmentsRef,
        attachmentsLoaded: hydratedRef,
        setAttachments: setPendingAttachments,
      }),
    [sessionId, pendingAttachmentsRef, hydratedRef, setPendingAttachments],
  );
  const sendNow = useCallback(
    async (text: string, attachments?: PromptAttachmentInput[], place?: SendPlace) => {
      const settle = composerFieldRef.current?.sending?.(text);
      const sentAt = nextRevision();
      const outcome = await (place ? send(text, attachments, place) : send(text, attachments));
      if (outcome.kind === "unsent" && outcome.attachments?.length) await attachmentWritesSettled(sessionId);
      // Not before the text is back in the field, so nothing may wait between here and `load`.
      queueMicrotask(() => settle?.(outcome.kind === "accepted" ? (outcome.edited ?? text) : null));
      if (outcome.kind !== "unsent") return outcome;
      const owner = composerAcceptingRestore(sessionId, outcome.text);
      if (owner) {
        if (outcome.rowId) restoreUnsentPrompt(outcome.rowId, outcome.message ?? undefined);
        else if (outcome.message) showSendFailure(outcome.message);
        owner.field.current!.load(outcome.text);
        if (outcome.attachments?.length) void owner.setAttachments(outcome.attachments, sentAt);
        return outcome;
      }
      if (outcome.rowId) markPromptNotSent(outcome.rowId, outcome.text, outcome.attachments, outcome.reason);
      else keepNotSent(outcome.text, outcome.attachments, outcome.reason);
      return outcome;
    },
    [send, restoreUnsentPrompt, markPromptNotSent, keepNotSent, showSendFailure, sessionId],
  );
  // One per message: a later press replaces it.
  const freeWatches = useRef(new Map<string, { check: () => void; stop: () => void }>());
  // Each Edit's file read; only the latest, in a runtime still mounted, fills the box. A send meanwhile cancels it.
  const editSeq = useRef(0);
  const editPending = useRef(false);
  const stopEditWatch = useRef<(() => void) | null>(null);
  useEffect(() => {
    const watches = freeWatches.current;
    return () => {
      for (const { stop } of watches.values()) stop();
      watches.clear();
      editSeq.current++;
      stopEditWatch.current?.();
    };
  }, [sessionId]);
  // Any send cancels an Edit still reading its files, saying so once.
  const cancelPendingEdit = useCallback(() => {
    if (!editPending.current) return;
    editPending.current = false;
    editSeq.current++;
    reportInfo(NOT_LOADED);
  }, []);
  const sendPrompt = useCallback(
    (text: string, attachments?: PromptAttachmentInput[]) => {
      cancelPendingEdit();
      return sendNow(text, attachments);
    },
    [cancelPendingEdit, sendNow],
  );
  const { retryRejectedPrompt: retryRefused } = acp;
  const retryRejectedPrompt = useCallback(
    (prompt: RejectedPrompt) => {
      cancelPendingEdit();
      return retryRefused(prompt);
    },
    [cancelPendingEdit, retryRefused],
  );
  // Loading the stored files can free the box without a draft change.
  useEffect(() => {
    for (const { check } of [...freeWatches.current.values()]) check();
  }, [pendingAttachments]);
  // The box counts as emptied once its draft is saved empty.
  const watchFree = useCallback(
    (id: string, onFree: () => void) => {
      const check = () => {
        if (!composerAcceptingRestore(sessionId, "")) return;
        stop();
        freeWatches.current.delete(id);
        onFree();
      };
      const stop = subscribeDrafts(check, new Set([sessionId]));
      freeWatches.current.set(id, { check, stop });
    },
    [sessionId],
  );
  const putBackLabelledPrompt = useCallback(
    (id: string, attempt: number | undefined, browserLabel?: number | null, onFree?: () => void) => {
      freeWatches.current.get(id)?.stop();
      freeWatches.current.delete(id);
      const row = displayActivity.find((r) => r.id === id && r.kind === "user_prompt");
      const owner = row && composerAcceptingRestore(sessionId, row.text);
      if (!row || !owner) {
        if (onFree) watchFree(id, onFree);
        return "busy" as const;
      }
      // A landed server row the Daemon didn't label shows this browser's attempt, which may still hold the bytes. A
      // file is in memory as a data URL; one read back after a reload, or from the Daemon, isn't.
      const browser = acp.state.optimisticRows.find((r) => r.id === id && r.notSent);
      const from = browser?.attachments?.length ? browser : row;
      const files = (from.attachments ?? []).flatMap((a) => {
        const data = /^data:[^;,]+;base64,(.*)$/.exec(a.url)?.[1];
        return data === undefined ? [] : [{ kind: a.kind, mimeType: a.mimeType, name: a.name, dataB64: data }];
      });
      const notKept = (from.attachments?.length ?? 0) - files.length + (from.attachmentsNotKept ?? 0);
      owner.field.current!.load(row.text);
      const filesStored = files.length > 0 ? owner.setAttachments(files) : Promise.resolve(true);
      // The row stays as the copy to retry from until the text and files are stored. A Send meanwhile takes them, so
      // only this write's own result counts. Storing the text now also makes another tab's Put back find the box taken.
      const textStored = setDraft(sessionId, row.text);
      void filesStored.then((stored) => {
        if (stored && textStored) removeLabelledPrompt(id, attempt, browserLabel);
      });
      // Timed: on a phone a toast sits over Send, and the text just put back is ready to send.
      if (notKept > 0)
        reportInfo(
          notKept === 1
            ? "Put back without its attachment, which wasn't kept; add it again."
            : `Put back without its ${notKept} attachments, which weren't kept; add them again.`,
        );
      return "put" as const;
    },
    [displayActivity, acp.state.optimisticRows, sessionId, removeLabelledPrompt, watchFree],
  );
  const { promptCapabilities } = acp.state;
  // An Edit's files are checked against what the agent takes when they finish loading, not at the click.
  const capabilitiesRef = useRef(promptCapabilities);
  useEffect(() => {
    capabilitiesRef.current = promptCapabilities;
  }, [promptCapabilities]);
  const editPrompt = useCallback(
    (id: string, onFree: () => void) => {
      freeWatches.current.get(id)?.stop();
      freeWatches.current.delete(id);
      const row = displayActivity.find((r) => r.id === id && r.kind === "user_prompt");
      const owner = row && composerAcceptingRestore(sessionId, row.text);
      if (!row || !owner) {
        watchFree(id, onFree);
        return "busy" as const;
      }
      const stored = row.attachments ?? [];
      const lost = row.attachmentsNotKept ?? 0;
      const seq = ++editSeq.current;
      editPending.current = true;
      // Text or files put in the box meanwhile turn the Edit away, even once the box is empty again.
      let used = false;
      stopEditWatch.current?.();
      const stopWatch = subscribeDrafts(
        () => (used ||= getDraft(sessionId) !== "" || hasDraftAttachments(sessionId)),
        new Set([sessionId]),
      );
      stopEditWatch.current = stopWatch;
      // Text and files go in together once the files are read, so Send never goes out without them.
      void Promise.all(stored.map(loadStoredAttachment)).then((loaded) => {
        stopWatch();
        if (seq !== editSeq.current) return;
        editPending.current = false;
        const box = !used && composerAcceptingRestore(sessionId, row.text);
        if (!box) return reportInfo(NOT_LOADED);
        box.field.current!.load(row.text, true);
        setDraft(sessionId, row.text);
        // The composer would hide, and not send, a kind the agent no longer takes.
        const caps = capabilitiesRef.current;
        const read = loaded.filter((a): a is PromptAttachmentInput => a !== null);
        const files = read.filter((a) => !caps || kindSupported(a.kind, caps));
        if (files.length > 0) void box.setAttachments(files);
        const missing = stored.length - read.length + lost;
        const refused = read.length - files.length;
        const kind = refused === 1 ? "that kind of file" : "those kinds of file";
        const without = (n: number) => `Loaded without ${n === 1 ? "one attachment" : `${n} attachments`}`;
        const said = [
          missing > 0 && `${without(missing)}, which couldn't be reloaded; add ${missing === 1 ? "it" : "them"} again.`,
          refused > 0 && `${without(refused)}, because this agent doesn't accept ${kind}.`,
        ].filter(Boolean);
        if (said.length > 0) reportInfo(said.join(" "));
      });
      return "put" as const;
    },
    [displayActivity, sessionId, watchFree],
  );
  const resendPrompt = useCallback(
    (id: string) => {
      const row = displayActivity.find((r) => r.id === id && r.kind === "user_prompt");
      if (!row) return;
      const stored = row.attachments ?? [];
      cancelPendingEdit();
      // Its place in the send order is taken at the click: a send made while its files are read waits behind it as a
      // waiting row, and the place is given up if they aren't read in time.
      const notResent = () =>
        reportError(
          "Could not reload this prompt's attachments, so it was not resent. Copy its text to send it without them.",
        );
      // Base64 grows each 3 bytes to 4 characters.
      const uploadChars = stored.reduce((sum, a) => sum + Math.ceil(a.size / 3) * 4, 0);
      const place = reserveSendPlace(sessionId, id, WRITE_RECEIPT_DEADLINE_MS, notResent, uploadChars);
      void Promise.all(stored.map(loadStoredAttachment)).then((loaded) => {
        // Out of time: the deadline said so already.
        if (!place.claim()) return;
        const files = loaded.filter((a): a is PromptAttachmentInput => a !== null);
        // A partial resend would differ from what was sent, as Retry says.
        if (files.length < stored.length || row.attachmentsNotKept) {
          place.release();
          return notResent();
        }
        void sendNow(row.text, files.length > 0 ? files : undefined, place);
      });
    },
    [displayActivity, sendNow, sessionId, cancelPendingEdit],
  );

  const visiblyBusy = isVisiblyBusy(acp.state);
  const { showMessageTimes } = useAcpPrefs();
  const messages = useMemo(
    () =>
      activityToThreadMessages(
        displayActivity,
        visiblyBusy,
        showClearedTurns,
        agentProfile.todos,
        agentProfile,
        showMessageTimes,
      ),
    [displayActivity, visiblyBusy, showClearedTurns, agentProfile, showMessageTimes],
  );
  const foldGeneration = useMemo(
    () => clearFoldGeneration(displayActivity, showClearedTurns),
    [displayActivity, showClearedTurns],
  );

  const adapter: ExternalStoreAdapter<ThreadMessageLike> = {
    messages,
    // NOT visiblyBusy: assistant-ui's own ComposerInput swallows Enter
    // outright when isRunning is true and the adapter has no queue
    // capability (`if (threadState.isRunning && !hasQueue) return;`), so this
    // has to track only the main turn, exactly like Composer.tsx's turnActive
    // gate, or a background sub-agent with an idle main turn silently eats
    // every keystroke.
    isRunning: acp.state.turnActive,
    convertMessage: identityMessage,
    // The idle Enter path: text comes from the message, attachments from our staging.
    onNew: async (msg) => {
      const text = msg.content
        .map((c) => (c.type === "text" ? c.text : ""))
        .join("")
        .trim();
      const attachments = [...pendingAttachmentsRef.current];
      if (!text && attachments.length === 0) return;
      const scheduled = getScheduleAttempt(sessionId);
      if (scheduled?.text.trim() === text) {
        composerFieldRef.current?.load(scheduled.text);
        return;
      }
      // Clear drafts before awaiting: an unmount mid-send must not rehydrate what was sent.
      clearSentDraft(sessionId);
      clearSentAttachments();
      await sendPrompt(text, attachments);
    },
    onCancel,
  };

  return (
    <RuntimeHost key={foldGeneration} adapter={adapter}>
      {children({
        state: acp.state,
        status: acp.status,
        hasEverOpened: acp.hasEverOpened,
        replayedWhileDown: acp.replayedWhileDown,
        snapshotSeen: acp.snapshotSeen,
        reconnecting: acp.reconnecting,
        retryCount: acp.retryCount,
        maxRetries: acp.maxRetries,
        manualReconnect: acp.manualReconnect,
        resolveApproval: acp.resolveApproval,
        resolveElicitation: acp.resolveElicitation,
        sendPrompt,
        resending: acp.resending,
        sendsHeld: acp.sendsHeld,
        composerFieldRef,
        queueClearState: acp.queueClearState,
        resumeAfterClear: acp.resumeAfterClear,
        retryRejectedPrompt,
        stopTurn: () => void onCancel(),
        canForceEndTurn,
        pendingAttachments,
        setPendingAttachments,
        clearSentAttachments,
        forceEndTurn: acp.forceEndTurn,
        cancelSubagent: acp.cancelSubagent,
        lastActivityRef: acp.lastActivityRef,
        dismissError: acp.dismissError,
        dismissPrimer: acp.dismissPrimer,
        markRestartStarted: acp.markRestartStarted,
        markRestartFailed: acp.markRestartFailed,
        dismissCompactionReminder: acp.dismissCompactionReminder,
        removeQueuedPrompt: acp.removeQueuedPrompt,
        editQueuedPrompt: acp.editQueuedPrompt,
        clearQueue: acp.clearQueue,
        sendQueuedNow: acp.sendQueuedNow,
        canSendQueuedNow: acp.canSendQueuedNow,
        sendNowInterruptsTurn: acp.sendNowInterruptsTurn,
        dismissRejectedPrompt: acp.dismissRejectedPrompt,
        dismissLabelledPrompt,
        putBackLabelledPrompt,
        editPrompt,
        resendPrompt,
        dismissModeSwitchFailed: acp.dismissModeSwitchFailed,
        dismissSessionNotice: acp.dismissSessionNotice,
        setConfigOption: acp.setConfigOption,
        dismissConfigOptionSwitchFailed: acp.dismissConfigOptionSwitchFailed,
        canLoadEarlierHistory: canOfferEarlier(canLoadEarlier, hasMoreOlder),
        loadEarlierHistory,
        loadingEarlierHistory: loadingOlder,
      })}
    </RuntimeHost>
  );
}
