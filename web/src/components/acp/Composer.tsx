// Structured view composer: assistant-ui's ComposerPrimitive with `@` file and
// `/` command trigger popovers, attachments, queue recall, and draft persistence.

import { ComposerPrimitive } from "@assistant-ui/react";
import { BUTTON_INLINE, MENU, MENU_OPTION_ROW } from "../../lib/surfaces";
import { unstable_defaultDirectiveFormatter as defaultDirectiveFormatter } from "@assistant-ui/core";
import {
  useCallback,
  useEffect,
  useEffectEvent,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";
import { AtSign, Paperclip, Pencil, Plus, Slash } from "lucide-react";

import { useDictation } from "../../hooks/useDictation";
import { useFocusTerminalTarget } from "../../hooks/useFocusTerminalTarget";
import { useIsWideViewport } from "../../hooks/useIsWideViewport";
import { useMobileKeyboard } from "../../hooks/useMobileKeyboard";
import { useSkillIndex } from "../../hooks/useSkillIndex";
import { consumeComposerPrefill, requestComposerPrefill, subscribeComposerPrefill } from "../../lib/composerPrefill";
import {
  clearScheduleAttempt,
  clearSentDraft,
  getScheduleAttempt,
  saveScheduleAttempt,
  useScheduleAttempt,
  type ScheduleAttempt,
} from "../../lib/acpDrafts";
import { newRandomId } from "../../lib/randomId";
import { reportError } from "../../lib/toastBus";
import type { ComposerField } from "./composerField";
import type { AcpState, PromptAttachmentInput, PromptCapabilities, QueuedPrompt } from "../../lib/acpTypes";
import { isImeComposing } from "../../lib/ime";
import { isIOS, isStandalone } from "../../lib/platform";
import { sessionEntries } from "../../lib/pluginUi";
import { usePluginUiEntries } from "../../lib/pluginUiContext";
import {
  consumePendingSwitchAgent,
  getPendingSwitchAgent,
  subscribePendingSwitchAgent,
} from "../../lib/switchAgentTrigger";
import { DictationControls, DictationNotices } from "../Dictation";
import { MessageField } from "../MessageField";
import { SendButton } from "../SendButton";
import { MESSAGE_FRAME, messageFieldClass } from "../messageFieldClasses";
import { PluginComposerActionRows, PluginComposerActions, PluginComposerStatus } from "../plugin/PluginSlots";
import { composerDraftOperation, type ComposerDraftOperation } from "../plugin/composerDraftOperation";
import {
  AttachmentChips,
  ModePicker,
  PopoverItems,
  QueueSendButton,
  StopButton,
  ToolbarButton,
  AuthStatusHint,
  UsageHint,
} from "./ComposerControls";
import { savesRecalled } from "./recallNav";
import type { SignInContext } from "./SignInPopover";
import { SendLaterMenu } from "./ScheduledPrompts";
import type { useScheduledPrompts } from "./useScheduledPrompts";
import {
  acceptForCaps,
  composerWrapperLayout,
  decideArrowRecall,
  decideBeforeInputAction,
  decideEnterAction,
  fitTextareaFallback,
  insertAtCaret,
  insertNewlineAtCaret,
  insertRawTextAtCaret,
  insertSlashCommand,
  IOS_ACCESSORY_BAR_PX,
  writeDictatedText,
} from "./composerInput";
import { SessionConfigControls, type ModelDefaultTarget } from "./SessionConfigControls";
import { ComposerSheet, MobileComposerControls } from "./MobileComposerControls";
import { buildMobileOptionRows } from "./mobileComposerOptions";
import { SwitchAgentModal } from "./SwitchAgentModal";
import {
  useAttachments,
  useComposerClient,
  useDraftPersistence,
  useIsMobileInput,
  useLoadText,
  useQueueRecall,
  useTriggerAdapters,
  type ComposerClient,
  type ComposerCompositionControl,
  type CompositionSendResult,
} from "./useComposerHooks";
import { useDictationBurstGuard } from "./useDictationBurstGuard";
import { useProviderSwitch } from "./useProviderSwitch";
import { TRANSCRIPT_COLUMN } from "./transcriptColumn";
import type { AcpContext } from "./AcpRuntime";

interface Props {
  /** False for a hidden or covered retained view: it takes no focus requests. */
  active?: boolean;
  sessionId: string;
  /** Helps the Speech server spell the Session's name. */
  sessionTitle?: string;
  currentAgent: AcpState["agent"];
  /** Pinned LLM backend, or null when the host environment decides. */
  currentProvider: string | null;
  availableModes: AcpState["availableModes"];
  currentModeId: AcpState["currentModeId"];
  /** Fallback when the agent advertises no modes. */
  legacyMode: AcpState["mode"];
  configOptions: AcpState["configOptions"];
  pendingConfigOption: AcpState["pendingConfigOption"];
  setConfigOption: (configId: string, value: string) => void | Promise<void>;
  /** Offers the picked model as the Agent's default; absent where Settings can't be written. */
  modelDefault?: ModelDefaultTarget | null;
  sessionUsage: AcpState["sessionUsage"];
  authStatus: AcpState["authStatus"];
  /** Feeds the Not logged in label's sign-in steps and actions. */
  signIn?: SignInContext;
  availableCommands: AcpState["availableCommands"];
  /** Current live daemon snapshot permits native input; a socket alone is insufficient. */
  connected: boolean;
  /** Exact current host intent may be stopped without granting any Native action. */
  canCancelHostIntent: boolean;
  canForceEndTurn: boolean;
  stopTurn: () => void;
  /** Explicit managed wake/queue intent; the daemon still rechecks admission. */
  canSubmit: boolean;
  /** For a Session that has never started: the Agent it waits for. */
  waitingFor?: string | null;
  /** Why nothing may be sent; shown as the placeholder while typing and sending are off. */
  blockedReason?: string | null;
  /** What Send does instead of sending now, shown under the composer. */
  sendReason?: string | null;
  /** The Daemon is unreachable: a send that fails then is marked in the transcript, so Send promises no later
   *  delivery. */
  serverDown?: boolean;
  /** The Worker is running; only the connection is down. */
  connecting?: boolean;
  /** Mid-turn the textarea stays editable and sends go through the queue. */
  turnActive: boolean;
  /** Queue path used by the custom send buttons and mid-turn Enter, which the primitive blocks. */
  enqueuePrompt: (
    text: string,
    attachments?: PromptAttachmentInput[],
  ) => void | CompositionSendResult | Promise<unknown>;
  queueClearState: AcpContext["queueClearState"];
  resumeAfterClear: () => void;
  promptCapabilities: PromptCapabilities | null;
  /** Owned by AcpRuntime so the idle Enter path can read them on submit. */
  pendingAttachments: PromptAttachmentInput[];
  /** Set while mounted, so an unsent send can refill this field (AcpRuntime). */
  composerFieldRef?: React.RefObject<ComposerField | null>;
  setPendingAttachments: React.Dispatch<React.SetStateAction<PromptAttachmentInput[]>>;
  /** After a send: empties the box and clears stored files only while they are this tab's. */
  clearSentAttachments: () => void;
  operationRetryActive: boolean;
  compositionControlRef: React.RefObject<ComposerCompositionControl | null>;
  attachmentReadGenerationRef: React.RefObject<number>;
  /** Replaces the text and focuses; a fresh `id` re-applies the same text. */
  primerPrefill?: { id: string; text: string } | null;
  /** Oldest first; source for ArrowUp/ArrowDown recall. */
  queuedPrompts: QueuedPrompt[];
  editQueuedPrompt: (id: string, text: string) => Promise<boolean>;
  /** The composer is folded away. */
  dictationOff?: boolean;
  scheduled?: ReturnType<typeof useScheduledPrompts>;
}

const STOP_AND_SAVE = "Stop and save";
const POPOVER_CLASS = `absolute bottom-full left-0 right-0 mb-2 z-30 overflow-hidden ${MENU} !py-0`;

export function Composer(props: Props) {
  const { sessionId, turnActive, connected, canSubmit, promptCapabilities, queuedPrompts, compositionControlRef } =
    props;
  const taRef = useRef<HTMLTextAreaElement | null>(null);
  const fileInputRef = useRef<HTMLInputElement | null>(null);
  const { client, composerText, draftTextRef, compositionRevisionRef } = useComposerClient();
  useLayoutEffect(() => {
    compositionRevisionRef.current += 1;
    return () => {
      compositionRevisionRef.current += 1;
    };
  }, [sessionId, props.pendingAttachments, compositionRevisionRef]);
  const loadText = useLoadText(client, taRef);
  const attachments = useAttachments(
    promptCapabilities,
    props.pendingAttachments,
    props.setPendingAttachments,
    props.attachmentReadGenerationRef,
  );
  const { fileAdapter, slashAdapter } = useTriggerAdapters(sessionId, props.availableCommands);
  const skillIndex = useSkillIndex();
  const isMobile = useIsMobileInput();
  const isWideViewport = useIsWideViewport();
  const phoneLayout = isMobile && !isWideViewport;
  const { keyboardOpen } = useMobileKeyboard();
  // Regular iOS Safari already lifts the composer by keyboardHeight; only the PWA needs this.
  const iosPwa = useMemo(() => isIOS() && isStandalone(), []);
  const editableQueue = useMemo(() => queuedPrompts.filter((prompt) => !prompt.held), [queuedPrompts]);
  const clearing = props.queueClearState !== null;
  const clearUnconfirmed = clearing && props.queueClearState !== "pending";
  const canResumeAfterClear = props.queueClearState === "resumable";
  // Whether dictation wrote the stored draft, which a recalled queued message is not.
  const dictated = useRef(false);
  // A recalled message kept in the box becomes the draft, which dictation did not write.
  const keepRecalled = useCallback(() => {
    dictated.current = false;
  }, []);
  const recall = useQueueRecall(editableQueue, client, loadText, clearing, keepRecalled);
  const { recallRef } = recall;
  const dictating = props.active !== false && !props.blockedReason && !props.dictationOff;
  const markEdited = useCallback(() => {
    if (!recallRef.current) dictated.current = false;
  }, [recallRef]);
  /** Loads text that replaces the draft like an edit, so it is stored even when dictation wrote the old one. */
  const loadEdit = useCallback(
    (text: string, focus = true) => {
      markEdited();
      loadText(text, focus);
    },
    [loadText, markEdited],
  );
  const dictation = useDictation(
    {
      read: () => {
        const { text, selectionStart, selectionEnd } = pluginSnapshot(client, taRef);
        return { text, start: selectionStart, end: selectionEnd };
      },
      write: (text, caret) => {
        writeDictatedText(taRef, text, caret);
        if (!recallRef.current) dictated.current = true;
      },
    },
    // A recalled queued message is another text than the draft, so recalling or leaving it drops a recording.
    {
      hints: props.sessionTitle ? [props.sessionTitle] : [],
      enabled: dictating,
      scope: props.operationRetryActive ? "operation-retry" : recall.recallId,
    },
  );
  const pendingSend = useRef<{
    sessionId: string;
    text: string;
    files: PromptAttachmentInput[];
    dictated: object | null;
  } | null>(null);
  const cancelPendingSend = useCallback(() => {
    pendingSend.current = null;
  }, []);
  const addFiles = (files: FileList | File[]) => {
    cancelPendingSend();
    void attachments.addFiles(files);
  };
  // The strip above the field says why Send is off while a Clear stays unconfirmed or settles over a recalled message.
  const offForClear = clearUnconfirmed || (clearing && !!recall.recallInfo);
  const scheduled = props.operationRetryActive ? undefined : props.scheduled;
  const scheduleAttempt = useScheduleAttempt(sessionId);
  const awaitingSave = scheduleAttempt?.text.trim() === composerText.trim();
  const scheduleSendBlocked = !!scheduled?.pending || awaitingSave;
  const canSubmitDraft =
    canSubmit &&
    !props.blockedReason &&
    !dictation.busy &&
    !offForClear &&
    (composerText.trim().length > 0 || attachments.supported.length > 0);
  const saves = canSubmit && !clearing && savesRecalled(queuedPrompts, recall.recallId, composerText);
  const recalledHeld = !clearing && queuedPrompts.some((p) => p.id === recall.recallId && p.held);
  const recalledQueued = queuedPrompts.some((p) => p.id === recall.recallId && !p.held);
  const canSend = !dictation.busy && !scheduleSendBlocked && (canSubmitDraft || (recalledHeld && !props.blockedReason));
  // A touch keyboard's Enter adds a line, so there Send is what submits.
  const submitKey = isMobile ? "Send" : "Enter";
  const sendReason = offForClear
    ? null
    : saves
      ? "Save queued message"
      : recalledHeld
        ? "Keep as draft"
        : props.sendReason;
  const line =
    offForClear || saves || recalledHeld
      ? null
      : awaitingSave && !scheduled?.pending
        ? "Retry the scheduled save before sending this draft."
        : props.sendReason;
  const reasonId = line ? `composer-reason-${sessionId}` : undefined;
  // Send's own fallbacks promise a send on resume or reconnect, which neither an unreachable Daemon nor a Clear that
  // holds Send off can keep.
  const sendTitle =
    props.blockedReason ??
    (canSend ? (sendReason ?? (props.serverDown ? "Can't reach the Daemon right now." : null)) : null);
  const sendLabel = props.blockedReason ?? sendReason ?? (props.serverDown || offForClear ? "Send message" : null);
  const { invalidateReads } = attachments;
  const { applyRecall } = recall;
  const captureOwnership = useCallback(() => {
    const submittedRevision = compositionRevisionRef.current;
    return () => compositionRevisionRef.current === submittedRevision;
  }, [compositionRevisionRef]);
  useLayoutEffect(() => {
    const control: ComposerCompositionControl = {
      reset: () => {
        invalidateReads();
        cancelPendingSend();
        applyRecall(null);
        loadText("");
      },
      restoreText: loadText,
      captureOwnership,
    };
    compositionControlRef.current = control;
    return () => {
      if (compositionControlRef.current === control) compositionControlRef.current = null;
    };
  }, [invalidateReads, loadText, compositionControlRef, applyRecall, captureOwnership, cancelPendingSend]);
  const provider = useProviderSwitch(sessionId, props.currentAgent, props.currentProvider);
  const scheduleLifetime = useRef<AbortSignal | null>(null);
  useEffect(() => {
    const lifetime = new AbortController();
    scheduleLifetime.current = lifetime.signal;
    return () => lifetime.abort();
  }, [sessionId]);
  const savedAttempt = useRef<ScheduleAttempt | null>(null);
  /** Clears the draft if it still is `text`: in the box, or beneath a recalled message, which stays. */
  const clearSaved = (text: string) => {
    const cursor = recallRef.current;
    if ((cursor ? cursor.stashedDraft : client.getState().text) !== text) return false;
    if (cursor) cursor.stashedDraft = "";
    else loadText("");
    clearSentDraft(sessionId);
    return true;
  };
  /** A confirmed save's text is scheduled, even when another tab settled the attempt first, unless a newer attempt
   *  took its place. */
  const clearConfirmed = (attempt: ScheduleAttempt) => {
    const marker = getScheduleAttempt(attempt.sessionId);
    if (marker && (marker.id !== attempt.id || !clearScheduleAttempt(attempt))) return false;
    return clearSaved(attempt.text);
  };
  const saveForLater = async (dueAt: string | null) => {
    if (!scheduled || scheduled.pending || props.blockedReason || offForClear || recall.recallRef.current) return false;
    const prior = getScheduleAttempt(sessionId);
    const text = client.getState().text;
    if (!prior && (!text.trim() || props.pendingAttachments.length > 0)) return false;
    const attempt = prior ?? { id: newRandomId(), text, dueAt, sessionId };
    if (!prior && !saveScheduleAttempt(attempt)) return false;
    const lifetime = scheduleLifetime.current;
    const dictated = dictation.latest();
    const result = await scheduled.update({
      action: "create",
      id: attempt.id,
      text: attempt.text,
      due_at: attempt.dueAt,
      ...(prior ? { retry: true } : {}),
    });
    // A replacement Composer may already have restored this draft. Let it resolve
    // the attempt with the same ID instead of clearing text from the old mount.
    if (lifetime?.aborted || result === "unknown") return result === "saved";
    // A dictation started meanwhile may still write into this text. Until it ends, the attempt stays, so that a reload
    // still knows the text as scheduled.
    if (result === "saved" && dictation.running()) {
      savedAttempt.current = attempt;
      return true;
    }
    if (result !== "saved") {
      clearScheduleAttempt(attempt);
      return false;
    }
    if (clearConfirmed(attempt) && !dictation.unfinished(dictated)) dictation.sent(attempt.text);
    return true;
  };
  // Text the dictation left as it was is scheduled already: another Send would send it twice.
  const settleSaved = useEffectEvent(() => {
    const attempt = savedAttempt.current;
    savedAttempt.current = null;
    if (attempt) clearConfirmed(attempt);
  });
  useEffect(() => {
    if (!dictation.busy) settleSaved();
  }, [dictation.busy]);
  const [addSheetOpen, setAddSheetOpen] = useState(false);
  const phoneOptionsSheet =
    phoneLayout &&
    buildMobileOptionRows({
      configOptions: props.configOptions,
      provider: provider.current,
      includeProvider: !!provider.set,
    }).length > 0;

  /** Messages that are not on their way yet, by their text. */
  const settling = useRef(new Map<string, (accepted: string | null) => void>());
  /** Try again goes with the text it belongs to; an empty box sends nothing, and leaving a queued message drops it. */
  const retireDictation = useCallback(() => {
    const { text } = client.getState();
    if (!text.trim() && attachments.supported.length === 0) return;
    dictation.sent(text, new Promise((resolve) => settling.current.set(text.trim(), resolve)));
    dictated.current = false;
  }, [client, attachments.supported, dictation]);
  const submitComposer = useCallback(() => {
    if (
      props.blockedReason ||
      clearUnconfirmed ||
      dictation.busy ||
      props.scheduled?.pending ||
      getScheduleAttempt(sessionId)?.text.trim() === client.getState().text.trim()
    )
      return;
    const cur = recall.recallRef.current;
    if (cur && !props.operationRetryActive) {
      if (clearing) return;
      const prompt = queuedPrompts.find((p) => p.id === cur.id);
      if (prompt?.held) {
        recall.applyRecall(null);
        return keepRecalled();
      }
      if (!canSubmit) return;
      const draft = client.getState().text;
      if (savesRecalled(queuedPrompts, cur.id, draft)) {
        const spoken = dictation.latest();
        void props.editQueuedPrompt(cur.id, draft.trim()).then((saved) => {
          if (!saved || recall.recallRef.current !== cur || client.getState().text !== draft) return;
          // Leaving the message would drop a recording made meanwhile.
          if (dictation.unfinished(spoken)) return;
          recall.applyRecall(null);
          client.setText("");
          if (taRef.current) taRef.current.style.height = "auto";
        });
        return;
      }
      recall.applyRecall(null);
    }
    if (!canSubmit) return;
    if (clearing) {
      if (props.operationRetryActive) return;
      const text = client.getState().text;
      const files = attachments.supported;
      if (text.trim() || files.length) pendingSend.current = { sessionId, text, files, dictated: dictation.latest() };
      return;
    }
    pendingSend.current = null;
    if (!props.operationRetryActive) retireDictation();
    void sendFromTextarea(
      taRef,
      client,
      props.enqueuePrompt,
      sessionId,
      attachments.supported,
      props.clearSentAttachments,
      props.operationRetryActive,
      captureOwnership(),
    );
  }, [
    canSubmit,
    client,
    props,
    sessionId,
    attachments.supported,
    queuedPrompts,
    recall,
    clearing,
    clearUnconfirmed,
    dictation,
    retireDictation,
    keepRecalled,
    captureOwnership,
  ]);

  /** A save stays a save: once the message can't be edited, its text must not go out as a new one. */
  const sendDictated = (pressed: string) => {
    if (pressed !== STOP_AND_SAVE || recalledQueued) return submitComposer();
    reportError("Queued message not saved: it can no longer be edited. Your text is still in the box.");
  };

  const completePendingSend = useEffectEvent(() => {
    const pending = pendingSend.current;
    if (!pending) return;
    if (
      pending.sessionId !== sessionId ||
      props.active === false ||
      clearUnconfirmed ||
      pending.text !== client.getState().text ||
      pending.files.length !== attachments.supported.length ||
      !pending.files.every((file, index) => file === attachments.supported[index])
    ) {
      pendingSend.current = null;
      return;
    }
    // The Daemon sends only settled readiness. A revocation can mean a new
    // conversation, so keep the draft but require a new Send.
    if (!canSubmit || props.blockedReason) {
      pendingSend.current = null;
      if (!props.blockedReason) reportError("Your message was not sent. Your draft is kept. Send it again when ready.");
      return;
    }
    // A dictation keeps a waiting Send until it ends: unchanged text then still goes.
    if (clearing || dictation.busy) return;
    pendingSend.current = null;
    // A recording made since then can still be tried again: the text is not complete.
    if (!dictation.unfinished(pending.dictated)) submitComposer();
  });
  useEffect(() => {
    completePendingSend();
  }, [
    sessionId,
    canSubmit,
    props.active,
    props.blockedReason,
    props.queueClearState,
    composerText,
    attachments.supported,
    dictation.busy,
  ]);

  usePluginDraftOperations(sessionId, client, taRef, markEdited);
  const { composerFieldRef } = props;
  useEffect(() => {
    if (!composerFieldRef) return;
    const field = {
      occupied: () => props.operationRetryActive || client.getState().text.trim() !== "" || recallRef.current !== null,
      load: (text: string) => loadEdit(text, false),
      sending: (text: string) => {
        const settle = settling.current.get(text);
        settling.current.delete(text);
        return settle;
      },
    };
    composerFieldRef.current = field;
    return () => {
      if (composerFieldRef.current === field) composerFieldRef.current = null;
    };
  }, [composerFieldRef, client, loadEdit, recallRef, props.operationRetryActive]);
  const readDraftText = useCallback(
    () => recallRef.current?.stashedDraft ?? draftTextRef.current,
    [draftTextRef, recallRef],
  );
  useDraftPersistence(sessionId, client, composerText, readDraftText, taRef, cancelPendingSend, dictated);
  // A handoff recap ends where the user's next request goes, so the draft follows it.
  // A remounted composer replays the primer, so once is enough.
  const prefillRecap = useCallback(
    (recap: string) => {
      const current = draftTextRef.current;
      if (!current.includes(recap)) loadEdit([recap, current].filter(Boolean).join("\n\n"));
    },
    [draftTextRef, loadEdit],
  );
  usePrimerPrefill(props.operationRetryActive ? null : props.primerPrefill, prefillRecap);
  const consumePrefill = useEffectEvent(() => {
    // Neither a recalled queued edit nor an unfinished recording is the Session draft.
    if (props.operationRetryActive || recallRef.current || dictation.running()) return;
    const text = consumeComposerPrefill(sessionId, draftTextRef.current);
    if (text !== null) loadEdit(text);
  });
  useEffect(() => {
    const consume = () => consumePrefill();
    const unsubscribe = subscribeComposerPrefill(consume);
    consume();
    return unsubscribe;
  }, [sessionId, recall.recallId, dictation.busy, props.operationRetryActive]);
  useInitialFocus(isMobile, taRef);
  // Sidebar session selection focuses the composer even when already mounted.
  useFocusTerminalTarget("composer", taRef, props.active);

  // Opened from the sidebar row's "Switch agent" item.
  const pendingSwitchAgentSessionId = useSyncExternalStore(
    subscribePendingSwitchAgent,
    getPendingSwitchAgent,
    () => null,
  );
  const dictationGuard = useDictationBurstGuard((text) => client.setText(text));

  const onKeyDown = (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
    // Dictation first: its Escape keeps a recalled message open, and the next one leaves it.
    if (dictation.busy && (e.key === "Enter" || e.key === "Escape")) {
      e.preventDefault();
      if (e.key === "Escape") dictation.cancel();
      return;
    }
    // Esc while browsing restores the draft, ahead of the primitive's own Escape handling.
    if (e.key === "Escape" && recall.recallRef.current != null) {
      e.preventDefault();
      e.stopPropagation();
      recall.cancelToDraft();
      return;
    }
    const el = taRef.current;
    const keys = {
      key: e.key,
      shiftKey: e.shiftKey,
      ctrlKey: e.ctrlKey,
      metaKey: e.metaKey,
      altKey: e.altKey,
      isComposing: isImeComposing(e),
    };
    // A held Enter sends once, here or through the primitive's own submit; its repeats may come
    // from a key pressed on a prompt card that handed focus here.
    if (e.repeat && decideEnterAction(keys, { isMobile, intercept: true }) === "send") {
      e.preventDefault();
      return;
    }
    const browsing = recall.recallRef.current != null;
    const recallAction = decideArrowRecall(keys, {
      caretAtStart: !!el && el.selectionStart === 0 && el.selectionEnd === 0,
      browsing,
      queueLen: editableQueue.length,
    });
    if (!props.operationRetryActive && !clearing && !dictation.busy && recallAction !== "default") {
      e.preventDefault();
      e.stopPropagation();
      recall.recall(recallAction);
      return;
    }
    if (
      !canSubmit &&
      !recalledHeld &&
      e.key === "Enter" &&
      !e.shiftKey &&
      !keys.isComposing &&
      (!isMobile || e.ctrlKey || e.metaKey)
    ) {
      e.preventDefault();
      e.stopPropagation();
      return;
    }
    const attachmentOnly = composerText.trim().length === 0 && attachments.supported.length > 0;
    if (
      decideEnterAction(keys, {
        isMobile,
        intercept: props.operationRetryActive || turnActive || browsing || attachmentOnly || scheduleSendBlocked,
      }) === "default"
    )
      return;
    e.preventDefault();
    e.stopPropagation();
    submitComposer();
  };

  const wrapperLayout = composerWrapperLayout({ keyboardOpen, accessoryBarPx: iosPwa ? IOS_ACCESSORY_BAR_PX : 0 });
  return (
    <div className={wrapperLayout.className} style={wrapperLayout.style}>
      <div
        data-session-composer
        className={TRANSCRIPT_COLUMN}
        onDragOver={(e) => {
          if (Array.from(e.dataTransfer?.types ?? []).includes("Files")) e.preventDefault();
        }}
        onDrop={(e) => {
          const dropped = e.dataTransfer?.files;
          if (!dropped || dropped.length === 0) return;
          e.preventDefault();
          if (attachments.enabled) addFiles(dropped);
        }}
      >
        <ComposerPrimitive.Unstable_TriggerPopoverRoot>
          <ComposerPrimitive.Root
            onSubmit={(e) => {
              // A form in a portal, such as the Speech server's setup, bubbles its submit here too.
              if (e.target !== e.currentTarget) return;
              if (!props.operationRetryActive && canSubmit && !clearing && !dictation.busy && !recall.recallRef.current)
                return retireDictation();
              e.preventDefault();
              submitComposer();
            }}
            className={MESSAGE_FRAME}
          >
            {recall.recallInfo && (
              <div className="flex items-center justify-between gap-2 rounded-t-lg border-b border-surface-700 bg-surface-800 px-3 py-1.5 text-xs md:text-meta text-text-secondary">
                <span className="flex items-center gap-1.5 font-medium text-text-primary">
                  <Pencil className="h-3.5 w-3.5 text-brand-400" />
                  Editing queued message {recall.recallInfo.pos} of {recall.recallInfo.total}
                </span>
                {/* A non-breaking space glues each separator to the text before it, so a wrap never starts a line with it. */}
                <span className="text-text-dim">
                  {clearing
                    ? "Waiting for Clear…\u00a0· Esc restores draft"
                    : recalledHeld
                      ? `Delivery unconfirmed\u00a0· ${submitKey} keeps it as a draft\u00a0· Esc restores draft`
                      : !canSubmit
                        ? "Saving unavailable\u00a0· Esc restores draft\u00a0· ↑ ↓ to browse"
                        : `${submitKey} saves\u00a0· Esc restores draft\u00a0· ↑ ↓ to browse`}
                </span>
              </div>
            )}

            <ComposerPrimitive.Unstable_TriggerPopover char="@" adapter={fileAdapter} className={POPOVER_CLASS}>
              <ComposerPrimitive.Unstable_TriggerPopover.Directive formatter={defaultDirectiveFormatter} />
              <PopoverItems trigger="@" />
            </ComposerPrimitive.Unstable_TriggerPopover>

            <ComposerPrimitive.Unstable_TriggerPopover char="/" adapter={slashAdapter} className={POPOVER_CLASS}>
              <ComposerPrimitive.Unstable_TriggerPopover.Action
                onExecute={(item) => insertSlashCommand(taRef, item)}
                removeOnExecute
              />
              <PopoverItems trigger="/" skillIndex={skillIndex} />
            </ComposerPrimitive.Unstable_TriggerPopover>

            {/* asChild: the default TextareaAutosize writes inline heights that override field-sizing. */}
            <MessageField dictation={dictation} size="text-sm">
              <ComposerPrimitive.Input
                asChild
                ref={taRef}
                rows={2}
                // Touch-primary Enter inserts a newline; sending is the Send button's job.
                unstable_insertNewlineOnTouchEnter
                // Cancel stays behind the Stop button; a stray Escape must not abort a turn.
                cancelOnEscape={false}
                disabled={!!props.blockedReason}
                aria-readonly={dictation.busy}
                aria-describedby={reasonId}
                placeholder={
                  props.blockedReason ??
                  (dictation.busy
                    ? "Listening…"
                    : turnActive
                      ? connected && promptCapabilities?.steering
                        ? "Add to the current turn… (the agent picks it up mid-work)"
                        : "Queue a follow-up… (sent when current turn ends)"
                      : "Send a message…  Type @ for files, / for commands")
                }
                onInput={(e) => fitTextareaFallback(e.currentTarget)}
                onFocus={() => {
                  // Belt and braces for UAs that lag the keyboard's layout-viewport update.
                  if (!isMobile) return;
                  window.setTimeout(() => {
                    taRef.current?.scrollIntoView({ block: "end", behavior: "smooth" });
                  }, 300);
                }}
                onBeforeInput={(e) => {
                  const ne = e.nativeEvent as InputEvent;
                  if (decideBeforeInputAction(ne.inputType, ne.isComposing, { isMobile }) === "newline") {
                    e.preventDefault();
                    e.stopPropagation();
                    insertNewlineAtCaret(taRef);
                    return;
                  }
                  // Must run before the primitive's onChange calls setText.
                  dictationGuard.observeInputType(ne.inputType, Date.now());
                }}
                onChange={(e) => {
                  // Only the user's own edits: a plugin's insert has no second chance.
                  if (e.nativeEvent.isTrusted && !dictation.accepts(e.currentTarget.value)) {
                    e.preventDefault();
                    return;
                  }
                  if (e.nativeEvent.isTrusted) markEdited();
                  compositionRevisionRef.current += 1;
                  cancelPendingSend();
                  // defaultPrevented makes the primitive skip its controlled-value flush during dictation.
                  if (dictationGuard.shouldSuppressUpstream(e.currentTarget.value)) e.preventDefault();
                }}
                // Flush dictation before a Send click reads the text.
                onBlur={() => dictationGuard.flushOnBlur()}
                onKeyDown={onKeyDown}
                onPaste={(e) => {
                  if (!attachments.enabled) return;
                  const files = Array.from(e.clipboardData?.items ?? [])
                    .filter((it) => it.kind === "file")
                    .map((it) => it.getAsFile())
                    .filter((f): f is File => f != null);
                  if (files.length === 0) return;
                  e.preventDefault();
                  addFiles(files);
                }}
                autoFocus={!isMobile}
                className={messageFieldClass(dictation.busy, "text-sm", "max-h-[200px]")}
              >
                <textarea />
              </ComposerPrimitive.Input>
            </MessageField>

            <AttachmentChips
              attachments={attachments.supported}
              onRemove={(index) => {
                cancelPendingSend();
                attachments.remove(index);
              }}
            />
            {clearing && (
              <div className="flex flex-wrap items-center gap-2 px-4 text-xs text-text-muted">
                <p role="status">
                  {clearUnconfirmed
                    ? "Clear is unconfirmed. Sending is paused and your draft is kept."
                    : "Waiting for Clear…"}
                  {canResumeAfterClear && " Resume to refresh the queue, then send your draft."}
                </p>
                {canResumeAfterClear && (
                  <button type="button" className={BUTTON_INLINE} onClick={props.resumeAfterClear}>
                    Resume sending
                  </button>
                )}
              </div>
            )}

            {dictating && (
              <div className="px-4 empty:hidden">
                <DictationNotices dictation={dictation} />
              </div>
            )}

            {/* The left cluster wraps on desktop rather than scrolls, which would clip the upward model dropdown. */}
            <div
              data-testid="composer-footer"
              className={`flex flex-wrap items-end gap-y-1 border-t border-surface-800/60 pb-2 pt-1.5 ${
                phoneLayout ? "gap-x-1 px-1" : "gap-x-2 px-2"
              }`}
            >
              <div
                className={`flex min-w-0 flex-1 items-center ${
                  phoneLayout ? "basis-0 flex-nowrap gap-x-px" : "basis-64 flex-wrap gap-x-1 gap-y-1"
                } ${dictation.busy ? "hidden" : ""}`}
              >
                {phoneLayout ? (
                  <ToolbarButton
                    icon={<Plus className="h-3.5 w-3.5" />}
                    label="Add to your message"
                    phone
                    onClick={() => setAddSheetOpen(true)}
                  />
                ) : (
                  <>
                    <ToolbarButton
                      icon={<AtSign className="h-3.5 w-3.5" />}
                      label="Add file context (@)"
                      hint="@"
                      onClick={() => insertAtCaret(taRef, "@")}
                    />
                    <ToolbarButton
                      icon={<Slash className="h-3.5 w-3.5" />}
                      label="Slash command (/)"
                      hint="/"
                      onClick={() => insertAtCaret(taRef, "/")}
                    />
                    <ToolbarButton
                      icon={<Paperclip className="h-3.5 w-3.5" />}
                      label={
                        attachments.enabled
                          ? "Attach files (image / audio / resource)"
                          : promptCapabilities
                            ? "This agent does not accept attachments"
                            : "Waiting for agent capabilities…"
                      }
                      disabled={!attachments.enabled}
                      onClick={() => fileInputRef.current?.click()}
                    />
                  </>
                )}
                <input
                  ref={fileInputRef}
                  type="file"
                  multiple
                  accept={acceptForCaps(promptCapabilities)}
                  className="hidden"
                  onChange={(e) => {
                    const picked = e.target.files;
                    if (picked && picked.length > 0) addFiles(picked);
                    // Reset so re-picking the same file fires onChange.
                    e.target.value = "";
                  }}
                />
                {!phoneLayout && <span className="mx-1 h-4 w-px bg-surface-700" aria-hidden />}
                {phoneLayout ? (
                  <>
                    <MobileComposerControls
                      nativeAvailable={connected}
                      focusAfterModeWithdrawal={() => taRef.current?.focus({ preventScroll: true })}
                      sessionId={sessionId}
                      availableModes={props.availableModes}
                      currentModeId={props.currentModeId}
                      legacyMode={props.legacyMode}
                      configOptions={props.configOptions}
                      pendingConfigOption={props.pendingConfigOption}
                      setConfigOption={props.setConfigOption}
                      provider={provider.current}
                      providerPending={provider.pending}
                      onSetProvider={provider.set}
                      providerLockedReason={turnActive ? "Switch providers once the turn finishes" : null}
                      modelDefault={props.modelDefault}
                      sessionUsage={props.sessionUsage}
                      authStatus={props.authStatus}
                      signIn={props.signIn}
                    />
                    {/* Kept while an Agent restart empties the status: it holds which steps were closed. */}
                    {(!phoneOptionsSheet || (props.authStatus?.kind ?? "none") === "none") && (
                      <AuthStatusHint authStatus={props.authStatus} signIn={props.signIn} signInPlacement="composer" />
                    )}
                  </>
                ) : (
                  <>
                    <fieldset disabled={!connected} className="contents">
                      <ModePicker
                        sessionId={sessionId}
                        availableModes={props.availableModes}
                        currentModeId={props.currentModeId}
                        legacyMode={props.legacyMode}
                        configOptions={props.configOptions}
                        pendingConfigOption={props.pendingConfigOption}
                        setConfigOption={props.setConfigOption}
                      />
                    </fieldset>
                    <SessionConfigControls
                      nativeAvailable={connected}
                      configOptions={props.configOptions}
                      pendingConfigOption={props.pendingConfigOption}
                      onSetConfigOption={props.setConfigOption}
                      provider={provider.current}
                      providerPending={provider.pending}
                      onSetProvider={provider.set}
                      providerLockedReason={turnActive ? "Switch providers once the turn finishes" : null}
                      modelDefault={props.modelDefault}
                    />
                    <AuthStatusHint authStatus={props.authStatus} signIn={props.signIn} />
                  </>
                )}
                {/* Last in the wrapping cluster: on a narrow footer it takes its own row instead of pushing Stop and Send off screen. */}
                <div
                  data-testid="composer-trailing"
                  className="ml-auto flex min-w-0 max-w-full items-center gap-2 pl-2 empty:hidden"
                >
                  <PluginComposerStatus sessionId={sessionId} />
                  {!phoneOptionsSheet && <UsageHint usage={props.sessionUsage} />}
                </div>
              </div>

              <div
                data-testid="composer-actions"
                className={`ml-auto flex items-center ${phoneLayout ? "gap-1" : "gap-2"} ${dictation.busy ? "min-w-0 flex-1" : "shrink-0"}`}
              >
                {!dictation.busy && !phoneLayout && (
                  <PluginComposerActions sessionId={sessionId} getSnapshot={() => pluginSnapshot(client, taRef)} />
                )}
                {(turnActive || props.canCancelHostIntent) && (
                  <StopButton
                    disabled={!connected && !props.canForceEndTurn && !props.canCancelHostIntent}
                    onCancel={props.stopTurn}
                    title={props.canCancelHostIntent && !turnActive ? "Stop the pending message" : undefined}
                  />
                )}
                {dictating && (
                  <DictationControls
                    dictation={dictation}
                    onSend={offForClear || scheduleSendBlocked ? undefined : sendDictated}
                    sendLabel={recalledQueued ? STOP_AND_SAVE : undefined}
                  />
                )}
                {dictation.busy ? null : turnActive ? (
                  <QueueSendButton
                    connected={connected}
                    waitingFor={props.waitingFor}
                    connecting={props.connecting}
                    steering={!!promptCapabilities?.steering}
                    disabled={!canSend}
                    title={sendTitle}
                    label={sendLabel}
                    onSend={submitComposer}
                  />
                ) : (
                  <SendButton
                    connected={connected || canSubmit}
                    waitingFor={props.waitingFor}
                    connecting={props.connecting}
                    disabled={!canSend}
                    title={sendTitle}
                    label={sendLabel}
                    onSend={submitComposer}
                  />
                )}
                {/* A phone has no room for it beside Stop and the microphone: Send later waits for the turn to end. */}
                {scheduled && !(phoneLayout && turnActive) && (
                  <SendLaterMenu
                    disabled={
                      !!props.blockedReason ||
                      offForClear ||
                      !!recall.recallInfo ||
                      (!scheduleAttempt && (!canSubmitDraft || props.pendingAttachments.length > 0))
                    }
                    pending={scheduled.pending}
                    attachments={props.pendingAttachments.length > 0}
                    save={saveForLater}
                    retry={scheduleAttempt ? { dueAt: scheduleAttempt.dueAt } : undefined}
                  />
                )}
              </div>
            </div>
          </ComposerPrimitive.Root>
        </ComposerPrimitive.Unstable_TriggerPopoverRoot>
        {/* Mounted while empty, so a reason that appears or changes is announced. */}
        <div role="status" data-testid="composer-reason-status">
          {recalledHeld && <span className="sr-only">Delivery unconfirmed: {submitKey} keeps it as a draft.</span>}
          {line && (
            <p
              id={reasonId}
              data-testid="composer-reason"
              className="mt-1.5 px-1 text-xs md:text-meta text-text-muted wrap-anywhere"
            >
              {line}
            </p>
          )}
        </div>
      </div>
      <SwitchAgentModal
        open={pendingSwitchAgentSessionId === sessionId}
        sessionId={sessionId}
        sessionTitle={props.sessionTitle}
        currentAgent={props.currentAgent}
        onClose={() => consumePendingSwitchAgent(sessionId)}
        onPrefill={(text) => requestComposerPrefill(sessionId, text, "before")}
        trigger="manual"
      />
      {phoneLayout && addSheetOpen && (
        <AddToMessageSheet
          attachAvailable={attachments.enabled}
          attachDetail={attachDetail(promptCapabilities)}
          onAttach={() => {
            setAddSheetOpen(false);
            fileInputRef.current?.click();
          }}
          onMention={() => {
            setAddSheetOpen(false);
            insertAtCaret(taRef, "@");
          }}
          onCommand={() => {
            setAddSheetOpen(false);
            insertAtCaret(taRef, "/");
          }}
          sessionId={sessionId}
          getSnapshot={() => pluginSnapshot(client, taRef)}
          onClose={() => setAddSheetOpen(false)}
        />
      )}
    </div>
  );
}

function attachDetail(caps: PromptCapabilities | null): string {
  if (!caps) return "Waiting for agent capabilities…";
  const kinds: string[] = [];
  if (caps.image) kinds.push("images");
  if (caps.audio) kinds.push("audio");
  if (caps.embeddedContext) kinds.push("files");
  if (kinds.length === 0) return "This agent does not accept attachments";
  return `Photo, camera or file · ${kinds.join(", ")}`;
}

function AddToMessageSheet({
  attachAvailable,
  attachDetail: detail,
  onAttach,
  onMention,
  onCommand,
  sessionId,
  getSnapshot,
  onClose,
}: {
  attachAvailable: boolean;
  attachDetail: string;
  onAttach: () => void;
  onMention: () => void;
  onCommand: () => void;
  sessionId: string;
  getSnapshot: () => { text: string; selectionStart: number; selectionEnd: number };
  onClose: () => void;
}) {
  const rows = [
    {
      id: "attach",
      icon: <Paperclip className="mt-0.5 size-3.5 shrink-0" aria-hidden />,
      label: "Attach",
      detail,
      disabled: !attachAvailable,
      onClick: onAttach,
    },
    {
      id: "mention",
      icon: <AtSign className="mt-0.5 size-3.5 shrink-0" aria-hidden />,
      label: "Mention a file",
      detail: "From the workspace · @",
      disabled: false,
      onClick: onMention,
    },
    {
      id: "command",
      icon: <Slash className="mt-0.5 size-3.5 shrink-0" aria-hidden />,
      label: "Run a command",
      detail: "Slash commands · /",
      disabled: false,
      onClick: onCommand,
    },
  ];
  return (
    <ComposerSheet title="Add to your message" label="Add to your message" testId="add-sheet" onClose={onClose}>
      <p className="px-1 pb-2 text-meta text-text-secondary">You can also type @ or / in the message.</p>
      <div role="group" aria-label="Add to your message" className="flex flex-col gap-1">
        {rows.map((row) => (
          <button
            key={row.id}
            type="button"
            data-testid={`mobile-add-${row.id}`}
            disabled={row.disabled}
            onClick={row.onClick}
            className={`${MENU_OPTION_ROW} rounded-lg ${row.disabled ? "opacity-50" : ""}`}
          >
            {row.icon}
            <span className="min-w-0 flex-1">
              <span className="block font-medium text-text-primary">{row.label}</span>
              <span className="block text-meta text-text-secondary">{row.detail}</span>
            </span>
          </button>
        ))}
      </div>
      <PluginComposerActionRows sessionId={sessionId} getSnapshot={getSnapshot} />
    </ComposerSheet>
  );
}

function pluginSnapshot(client: ComposerClient, taRef: React.RefObject<HTMLTextAreaElement | null>) {
  const ta = taRef.current;
  const text = client.getState().text;
  return {
    text,
    selectionStart: ta?.selectionStart ?? text.length,
    selectionEnd: ta?.selectionEnd ?? ta?.selectionStart ?? text.length,
  };
}

/** Apply each plugin draft operation once, keyed by plugin, entry, and operation id. */
function usePluginDraftOperations(
  sessionId: string,
  client: ComposerClient,
  taRef: React.RefObject<HTMLTextAreaElement | null>,
  markEdited: () => void,
) {
  const apply = useCallback(
    (operation: ComposerDraftOperation) => {
      markEdited();
      const ta = taRef.current;
      if (operation.kind === "set-text") {
        client.setText(operation.text);
        if (!ta) return;
        requestAnimationFrame(() => {
          const el = taRef.current;
          if (!el) return;
          el.focus();
          el.setSelectionRange(operation.text.length, operation.text.length);
          fitTextareaFallback(el);
        });
      } else if (!ta) {
        client.setText(`${client.getState().text}${operation.text}`);
      } else {
        insertRawTextAtCaret(ta, operation.text, operation.kind === "replace-selection");
      }
    },
    [client, taRef, markEdited],
  );
  const pluginUiEntries = usePluginUiEntries();
  const entries = useMemo(
    () => sessionEntries(pluginUiEntries, "composer-action", sessionId),
    [pluginUiEntries, sessionId],
  );
  const seenRef = useRef<Set<string>>(new Set());
  useEffect(() => {
    for (const entry of entries) {
      const draft = composerDraftOperation(entry);
      if (!draft) continue;
      const key = `${entry.plugin_id}:${entry.id}:${draft.id}`;
      if (seenRef.current.has(key)) continue;
      seenRef.current.add(key);
      apply(draft.operation);
    }
  }, [apply, entries]);
}

/** Load the primer text whenever a new prefill id arrives. */
function usePrimerPrefill(primerPrefill: Props["primerPrefill"], loadText: (text: string) => void) {
  const primerId = primerPrefill?.id ?? null;
  const primerText = primerPrefill?.text ?? null;
  // Mirrored into refs so the effect keys on the id alone.
  const primerIdRef = useRef(primerId);
  const primerTextRef = useRef(primerText);
  useLayoutEffect(() => {
    primerIdRef.current = primerId;
    primerTextRef.current = primerText;
  }, [primerId, primerText]);
  useLayoutEffect(() => {
    if (!primerIdRef.current || primerTextRef.current == null) return;
    loadText(primerTextRef.current);
  }, [loadText, primerId]);
}

/** Desktop only (focus pops the soft keyboard on mobile): focus on mount and
 *  reclaim briefly if focus fell back to body. */
function useInitialFocus(isMobile: boolean, taRef: React.RefObject<HTMLTextAreaElement | null>) {
  useEffect(() => {
    if (isMobile) return;
    const el = taRef.current;
    if (!el) return;
    el.focus();
    const reclaim = () => {
      const active = document.activeElement as HTMLElement | null;
      if (!active || active === document.body || active === el) el.focus();
    };
    const timers = [window.setTimeout(reclaim, 250), window.setTimeout(reclaim, 700)];
    return () => timers.forEach((t) => window.clearTimeout(t));
  }, [isMobile, taRef]);
}

/** Explicit Retry clears its submitted composition only if admission succeeds before any revision. */
async function sendFromTextarea(
  taRef: React.RefObject<HTMLTextAreaElement | null>,
  client: ComposerClient,
  enqueuePrompt: Props["enqueuePrompt"],
  sessionId: string,
  attachments: PromptAttachmentInput[],
  clearAttachments: () => void,
  preserveUntilAccepted: boolean,
  ownsComposition: () => boolean,
): Promise<void> {
  const text = client.getState().text.trim();
  if (!text && attachments.length === 0) return;
  const admission = enqueuePrompt(text, attachments.length > 0 ? attachments : undefined);
  if (preserveUntilAccepted && ((await admission) !== "consumed" || !ownsComposition())) return;
  client.setText("");
  clearSentDraft(sessionId);
  clearAttachments();
  if (taRef.current) taRef.current.style.height = "auto";
}
