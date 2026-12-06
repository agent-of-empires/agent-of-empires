import { useCallback, useEffect, useLayoutEffect, useReducer, useRef, useState } from "react";
import { flushSync } from "react-dom";
import { useIsCoarsePointer } from "../hooks/useIsCoarsePointer";
import { frameLines, useLiveTerminal } from "../hooks/useLiveTerminal";
import { useMobileKeyboard } from "../hooks/useMobileKeyboard";
import { useMobileKeyBar } from "../lib/mobileKeyBar";
import { MobileTerminalToolbar } from "./MobileTerminalToolbar";
import { TerminalComposeSheet } from "./TerminalComposeSheet";
import { MobileLiveTerminal } from "./MobileLiveTerminal";
import { TerminalTypingBar } from "./TerminalTypingBar";

/** The typing bar's padding above the screen edge with no key row under it, in pixels (index.css). */
function typingBarEdgeGap(): number {
  return parseFloat(getComputedStyle(document.documentElement).getPropertyValue("--typing-bar-edge-gap")) || 0;
}
import { ArrowJoystick } from "./ArrowJoystick";
import { useWebSettings } from "../hooks/useWebSettings";
import { invalidateRetainedImeContext, resetHiddenInput } from "../lib/mobileKeyboardProxy";
import { isSecretPromptAt } from "../lib/secretPrompt";
import { cursorLineIndex } from "../lib/liveMouse";
import { EMPTY_TYPED_LINE, typedLineEventForKeys, typedLineReducer } from "../lib/typedLine";
import { TerminalConnectionBanners } from "./TerminalConnectionBanners";
import { SessionRecoveryBanner } from "./acp/SessionBanners";
import { SessionErrorPanel } from "./SessionErrorPanel";
import { Spinner } from "./Dialog";
import { BUTTON_INLINE } from "../lib/surfaces";
import { ensureSession, ensureTerminal, isStartRefusal, pasteImage } from "../lib/api";
import { armClipboardWrite, writeClipboard } from "../lib/clipboard";
import type { ArmedClipboardWrite } from "../lib/clipboard";
import type { SessionResponse } from "../lib/types";
import {
  FOCUS_TERMINAL_EVENT,
  consumePendingTerminalFocus,
  focusIntentMatches,
  setPendingTerminalFocus,
  type FocusTerminalDetail,
} from "../lib/terminalFocus";
import { safeGetItem, safeRemoveItem, safeSetItem } from "../lib/safeStorage";
import { isSessionActive } from "../lib/session";
import { publishLivePane } from "../lib/liveControl";
import { LiveControlStrip } from "./LiveControlStrip";
import { PromptBlockedNote } from "./PromptBlockedNote";

interface Props {
  readOnly: boolean;
  session: SessionResponse;
  active?: boolean;
  recoveryCurrent?: boolean;
  /** Which tmux surface this view renders. */
  surface?: "agent" | "paired-host" | "paired-container";
  /** Paired-terminal instance index for the tabbed terminal groups (#2437).
   *  Ignored for the agent surface; 0 is the primary paired shell. */
  terminalIndex?: number;
}

/** How long a blocked key's "Not sent" text holds; each further blocked key restarts it. */
export const BLOCKED_HOLD_MS = 2000;
/** Past the fit's resize debounce: a view that reports no new grid by then claims with its last one. */
const CLAIM_FIT_DEADLINE_MS = 1000;
/** A claim the Daemon doesn't grant by then brings the strip back. */
const CLAIMING_TIMEOUT_MS = 5000;

const SURFACES = {
  agent: { wsPath: "live-ws", focusTarget: "agent" as const, dataTerm: "agent" },
  "paired-host": { wsPath: "terminal/live-ws", focusTarget: "paired" as const, dataTerm: "paired" },
  "paired-container": {
    wsPath: "container-terminal/live-ws",
    focusTarget: "paired" as const,
    dataTerm: "paired",
  },
};

/** Touch-device agent terminal: chrome around the capture-snapshot live pane (MobileLiveTerminal). */
export function LiveTerminalView({
  session,
  readOnly,
  active = true,
  surface = "agent",
  terminalIndex = 0,
  recoveryCurrent = false,
}: Props) {
  const base = SURFACES[surface];
  const { focusTarget, dataTerm } = base;
  // Two docks can each show a paired terminal, so paired focus intents name the one they mean.
  const focusIndex = surface === "agent" ? undefined : terminalIndex;
  const focusSession = surface === "agent" ? undefined : session.id;
  // Paired terminals carry their instance index as a query param so the
  // server attaches the right tmux session; the agent surface ignores it.
  const wsPath = surface === "agent" ? base.wsPath : `${base.wsPath}?index=${terminalIndex}`;
  // Touch-only chrome (the soft-keyboard toolbar and its toggle FAB) is pointless with a physical keyboard, so it
  // stays off fine-pointer devices now that this view also renders on desktop.
  const coarse = useIsCoarsePointer();
  const [recoverySnapshot, setRecoverySnapshot] = useState({
    id: session.id,
    projection: session.recovery,
    current: recoveryCurrent,
    diagnostic: session.recovery ?? null,
  });
  if (
    recoverySnapshot.id !== session.id ||
    recoverySnapshot.projection !== session.recovery ||
    recoverySnapshot.current !== recoveryCurrent
  ) {
    setRecoverySnapshot({
      id: session.id,
      projection: session.recovery,
      current: recoveryCurrent,
      diagnostic:
        recoverySnapshot.id === session.id &&
        (session.recovery === undefined || (!recoveryCurrent && session.recovery === null))
          ? recoverySnapshot.diagnostic
          : (session.recovery ?? null),
    });
  }
  const recovery =
    surface === "agent"
      ? (session.recovery ?? (recoverySnapshot.id === session.id ? recoverySnapshot.diagnostic : null))
      : null;
  const [ensureState, setEnsureState] = useState<"pending" | "ready" | "error">("pending");
  const [ensureWarning, setEnsureWarning] = useState<string | null>(null);
  const [ensureError, setEnsureError] = useState<string | null>(null);
  // An archived or trashed session stays refused until unarchived or restored, so Retry is pointless.
  const [ensureRetryable, setEnsureRetryable] = useState(true);
  // A launch (a Restart's included) holds the lifecycle reservation while the row reads Starting, and refuses an
  // ensure sent meanwhile; that ensure is sent again once the Session leaves Starting.
  const [ensureAfterStart, setEnsureAfterStart] = useState(false);
  // An Error Session isn't started on open, which would clear the error it reports (#5055); Restart starts it.
  const errored = surface === "agent" && session.status === "Error";
  // One deleted from the panel keeps it, without Restart.
  const [wasErrored, setWasErrored] = useState(errored);
  if (errored !== wasErrored && (errored || session.status !== "Deleting")) setWasErrored(errored);
  const errorHeld = errored || (wasErrored && session.status === "Deleting");
  const terminalReadOnly = readOnly || recovery !== null;
  const [observeTarget, setObserveTarget] = useState<{
    sessionId: string;
    expected: string;
    observeExpected: string;
  } | null>(null);
  const [observationError, setObservationError] = useState<string | null>(null);
  const observing =
    observeTarget !== null &&
    observeTarget.sessionId === session.id &&
    recoveryCurrent &&
    session.recovery?.actions.attach === true &&
    observeTarget.expected === session.recovery.expected &&
    observeTarget.observeExpected === session.recovery.observe_expected;
  const observationPath = observing
    ? `${base.wsPath}?observe=true&expected=${encodeURIComponent(observeTarget.expected)}&observe_expected=${encodeURIComponent(observeTarget.observeExpected)}`
    : wsPath;
  const clipboardArmRef = useRef<ArmedClipboardWrite | null>(null);
  const receiveAgentClipboard = useCallback((text: string) => {
    const armed = clipboardArmRef.current;
    clipboardArmRef.current = null;
    if (!armed?.resolve(text)) void writeClipboard(text);
  }, []);
  const armAgentClipboard = useCallback(() => {
    clipboardArmRef.current?.cancel();
    clipboardArmRef.current = armClipboardWrite();
  }, []);
  useEffect(
    () => () => {
      clipboardArmRef.current?.cancel();
      clipboardArmRef.current = null;
    },
    [],
  );
  // Each surface is its own pane, so a grid on one must not clear another's dismissal. Callers key this view by
  // session, surface and index, so the key is fixed for its lifetime.
  const pipeNoticeKey = `aoe-live-pipe-notice-dismissed:${session.id}:${surface}:${terminalIndex}`;
  const [pipeNoticeDismissed, setPipeNoticeDismissed] = useState(() => safeGetItem(pipeNoticeKey) !== null);
  const dismissPipeNotice = useCallback(() => {
    safeSetItem(pipeNoticeKey, "1");
    setPipeNoticeDismissed(true);
  }, [pipeNoticeKey]);
  const clearPipeNoticeDismissal = useCallback(() => {
    // Another tab may have stored a dismissal this view never saw.
    if (safeGetItem(pipeNoticeKey) !== null) safeRemoveItem(pipeNoticeKey);
    if (pipeNoticeDismissed) setPipeNoticeDismissed(false);
  }, [pipeNoticeDismissed, pipeNoticeKey]);
  const stripCollapseKey = `aoe-live-control-strip-collapsed:${session.id}:${surface}:${terminalIndex}`;
  const [stripCollapsed, setStripCollapsed] = useState(() => safeGetItem(stripCollapseKey) !== null);
  const collapseStrip = useCallback(() => {
    safeSetItem(stripCollapseKey, "1");
    setStripCollapsed(true);
  }, [stripCollapseKey]);
  const expandStrip = useCallback(() => {
    safeRemoveItem(stripCollapseKey);
    setStripCollapsed(false);
  }, [stripCollapseKey]);
  // Read-only live routes observe existing panes; their backend fences forbid creation, claims and resizing.
  const live = useLiveTerminal(
    observing ? session.id : !recovery && !errorHeld && (readOnly || ensureState === "ready") ? session.id : null,
    terminalReadOnly,
    observationPath,
    receiveAgentClipboard,
    clearPipeNoticeDismissal,
  );
  // The viewport hook supplies the iOS-regular-Safari bottom inset and the occlusion-based keyboardOpen used to
  // gate the pane's sizing latch (occlusion is what shrinks the container, whichever element is focused).
  const inputRef = useRef<HTMLTextAreaElement | null>(null);
  const { keyboardHeight, keyboardOpen } = useMobileKeyboard(inputRef);
  const [inputFocused, setInputFocused] = useState(false);
  const { settings: webSettings } = useWebSettings();
  const mobileKeyBar = useMobileKeyBar();
  const [proxyFocused, setProxyFocused] = useState(false);
  // App's keyboard proxy keeps focus after a tap on iOS and types into this terminal, so it counts as focus here.
  const terminalFocused = inputFocused || proxyFocused;
  // Focus stands in for the keyboard only until it first opens, since a tap focuses before iOS reports the keyboard.
  // After that the keyboard alone counts: Android's back gesture closes it but leaves the input focused.
  const [keyboardSeen, setKeyboardSeen] = useState(false);
  const seen = terminalFocused && (keyboardSeen || keyboardOpen);
  if (seen !== keyboardSeen) setKeyboardSeen(seen);
  const showKeyBar = mobileKeyBar === "always" || keyboardOpen || (terminalFocused && !keyboardSeen);
  // Mounted before the socket opens, like the typing bar, so the first resize counts it. With no keys the toolbar
  // renders nothing, so the bar keeps the bottom edge.
  const keyRowShown = !terminalReadOnly && coarse && showKeyBar && webSettings.mobileToolbarKeys.length > 0;
  // Under Only with keyboard the row comes and goes like the keyboard, so tmux's grid ignores it, whichever state the
  // first measurement sees. Hiding it gives the pane its height less the bottom gap the typing bar then takes. Under
  // Always the row is part of the layout and counts.
  const [keyRowEl, setKeyRowEl] = useState<HTMLDivElement | null>(null);
  const [keyRowSpace, setKeyRowSpace] = useState(0);
  useLayoutEffect(() => {
    if (!keyRowEl) return;
    const observer = new ResizeObserver(() => setKeyRowSpace(Math.max(0, keyRowEl.offsetHeight - typingBarEdgeGap())));
    observer.observe(keyRowEl);
    return () => observer.disconnect();
  }, [keyRowEl]);
  const transientRowHeight = keyRowShown && keyRowEl && mobileKeyBar === "keyboard" ? keyRowSpace : 0;
  const [typedLine, onTyped] = useReducer(typedLineReducer, EMPTY_TYPED_LINE);
  const notOwner = live.state.ownerKnown && !live.state.isOwner;
  // A reconnect keeps the line, as tmux does; another Session, a view-only switch or another window taking
  // control starts it over.
  const typedScope = `${session.id}:${readOnly}:${notOwner}`;
  const [typedFor, setTypedFor] = useState(typedScope);
  if (typedScope !== typedFor) {
    setTypedFor(typedScope);
    onTyped({ type: "clear" });
  }
  // A password prompt ending at the cursor hides the bar's copy of the line. A frame without a reliable cursor keeps
  // the last answer, so a prompt stays masked until a frame shows it gone.
  const frame = live.state.frame;
  const frameRows = frame?.cursor ? (frame.lines ?? frameLines(frame.content)) : null;
  const [secretPrompt, setSecretPrompt] = useState(false);
  const atSecretPrompt =
    frame?.cursor && frameRows
      ? isSecretPromptAt(
          frameRows,
          frame.wrapped,
          cursorLineIndex(frameRows.length, frame.rows, frame.cursor.y),
          typedLine,
        )
      : secretPrompt;
  if (atSecretPrompt !== secretPrompt) {
    setSecretPrompt(atSecretPrompt);
    onTyped({ type: "mask", on: atSecretPrompt });
  }
  // A new policy object revokes write admission, so only these fences replace it.
  const policyRef = useRef({ readOnly: terminalReadOnly, errorHeld, sessionId: session.id, surface, terminalIndex });
  useLayoutEffect(() => {
    policyRef.current = { readOnly: terminalReadOnly, errorHeld, sessionId: session.id, surface, terminalIndex };
    if (terminalReadOnly) inputRef.current?.blur();
  }, [terminalReadOnly, errorHeld, session.id, surface, terminalIndex]);
  const awaitingStart = ensureAfterStart && session.status === "Starting";
  const startRef = useRef({ status: session.status, awaitingStart });
  useLayoutEffect(() => {
    startRef.current = { status: session.status, awaitingStart };
  }, [session.status, awaitingStart]);
  useLayoutEffect(
    () => () => {
      policyRef.current.readOnly = true;
    },
    [],
  );
  const [ctrlActive, setCtrlActive] = useState(false);
  const ctrlActiveRef = useRef(false);
  const clearCtrl = useCallback(() => setCtrlActive(false), []);
  useEffect(() => {
    ctrlActiveRef.current = ctrlActive;
  }, [ctrlActive]);
  const [composeOpen, setComposeOpen] = useState(false);
  const [retryCompose, setRetryCompose] = useState<{ version: number; sessionId: string; expected: string } | null>(
    null,
  );
  const retryComposeAllowed =
    retryCompose === null ||
    (recoveryCurrent &&
      session.recovery?.actions.retry_operation === true &&
      retryCompose.sessionId === session.id &&
      retryCompose.expected === session.recovery.expected);

  const viewOnly = !readOnly && live.state.connected && notOwner;
  // Take control hides the strip first, so the claim resizes the pane once, to the grid without it.
  const { claimAfterResize } = live;
  const [claiming, setClaiming] = useState(false);
  if (claiming && (live.state.isOwner || !live.state.connected)) setClaiming(false);
  const claimingTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  useEffect(
    () => () => {
      if (claimingTimerRef.current) clearTimeout(claimingTimerRef.current);
    },
    [],
  );
  const takeControlRef = useRef<HTMLButtonElement | null>(null);
  // Where the Tab escape took focus from: the terminal's input or App's keyboard proxy.
  const escapeOriginRef = useRef<HTMLElement | null>(null);
  const takeControl = useCallback(() => {
    if (policyRef.current.readOnly) return;
    // The strip unmounts once claiming, so focus goes back to where it was; a touch tap restores nothing, so no
    // soft keyboard opens.
    if (document.activeElement === takeControlRef.current) {
      const origin = escapeOriginRef.current?.isConnected ? escapeOriginRef.current : null;
      (origin ?? (coarse ? null : inputRef.current))?.focus();
    }
    escapeOriginRef.current = null;
    setClaiming(true);
    claimAfterResize(CLAIM_FIT_DEADLINE_MS);
    if (claimingTimerRef.current) clearTimeout(claimingTimerRef.current);
    claimingTimerRef.current = setTimeout(() => setClaiming(false), CLAIMING_TIMEOUT_MS);
  }, [claimAfterResize, coarse]);
  const [blockedHold, setBlockedHold] = useState<string | null>(null);
  const holdTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  useEffect(
    () => () => {
      if (holdTimerRef.current) clearTimeout(holdTimerRef.current);
    },
    [],
  );
  const noteBlocked = useCallback(() => {
    setBlockedHold(
      readOnly
        ? "Not sent: this Daemon is read-only."
        : notOwner
          ? "Not sent. Take control to type."
          : "Not sent: terminal not connected.",
    );
    if (holdTimerRef.current) clearTimeout(holdTimerRef.current);
    holdTimerRef.current = setTimeout(() => {
      holdTimerRef.current = null;
      setBlockedHold(null);
    }, BLOCKED_HOLD_MS);
  }, [notOwner, readOnly]);
  // Holding control drops the hold at once: no notice may resize a terminal this tab sizes.
  const holdShown =
    blockedHold !== null && !claiming && (readOnly || notOwner || !live.state.connected) ? blockedHold : null;
  const { sendData, sendPaste, manualReconnect, reconnectAndClaim } = live;
  // Automatic redials keep the dismissal; only a reconnect the user asked for brings the notice back.
  const reconnect = useCallback(() => {
    clearPipeNoticeDismissal();
    manualReconnect();
  }, [clearPipeNoticeDismissal, manualReconnect]);
  // Explicit sends (toolbar, paste, compose) always report a drop; typed keys only when another window has
  // control or the Daemon is read-only, not while the connection banner already says why.
  const sendDataOrReport = useCallback(
    (data: string) => {
      const ok = sendData(data);
      if (!ok) noteBlocked();
      return ok;
    },
    [sendData, noteBlocked],
  );
  const sendPasteOrReport = useCallback(
    (text: string, submit: boolean) => {
      const ok = sendPaste(text, submit);
      if (!ok) noteBlocked();
      return ok;
    },
    [sendPaste, noteBlocked],
  );
  const sendTyped = useCallback(
    (data: string) => {
      const ok = sendData(data);
      if (!ok && (notOwner || readOnly)) noteBlocked();
      return ok;
    },
    [sendData, noteBlocked, notOwner, readOnly],
  );
  // While view only the terminal sends no keys, so during a hold Tab can reach Take control.
  const escapeTabToTakeControl = useCallback(() => {
    if (!viewOnly || holdShown === null || !takeControlRef.current) return false;
    escapeOriginRef.current = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    takeControlRef.current.focus();
    return true;
  }, [viewOnly, holdShown]);
  const slowWhileOwner =
    !terminalReadOnly && live.state.connected && live.state.isOwner && live.state.transportReason === "pipe_owned";
  const reconnectClaiming = useCallback(() => {
    clearPipeNoticeDismissal();
    reconnectAndClaim();
  }, [clearPipeNoticeDismissal, reconnectAndClaim]);
  useEffect(() => {
    const key = `${session.id}:${surface}:${terminalIndex}`;
    if (terminalReadOnly) {
      publishLivePane(key, null);
      return;
    }
    publishLivePane(key, {
      sessionId: session.id,
      surface,
      terminalIndex,
      viewOnly,
      claim: takeControl,
      slow:
        slowWhileOwner && !pipeNoticeDismissed ? { reconnect: reconnectClaiming, dismiss: dismissPipeNotice } : null,
    });
    return () => publishLivePane(key, null);
  }, [
    session.id,
    surface,
    terminalIndex,
    terminalReadOnly,
    viewOnly,
    takeControl,
    slowWhileOwner,
    pipeNoticeDismissed,
    reconnectClaiming,
    dismissPipeNotice,
  ]);
  // Out of band like the toolbar keys, so the retained IME syllable stops shadowing the line.
  const sendArrow = useCallback(
    (sequence: string) => {
      invalidateRetainedImeContext(inputRef.current);
      if (sendDataOrReport(sequence)) onTyped({ type: "clear" });
    },
    [sendDataOrReport],
  );
  const submitCompose = useCallback(
    (text: string, submit: boolean) => {
      if (!retryComposeAllowed) return false;
      invalidateRetainedImeContext(inputRef.current);
      const ok = sendPasteOrReport(text, submit);
      if (ok) onTyped(submit ? { type: "clear" } : { type: "paste", text });
      return ok;
    },
    [sendPasteOrReport, retryComposeAllowed],
  );
  const sendToolbarKeys = useCallback(
    (data: string) => {
      const ok = sendDataOrReport(data);
      if (ok) onTyped(typedLineEventForKeys(data));
      return ok;
    },
    [sendDataOrReport],
  );
  const sendToolbarPaste = useCallback(
    (text: string, submit: boolean) => {
      const ok = sendPasteOrReport(text, submit);
      if (ok) onTyped(submit ? { type: "clear" } : { type: "paste", text });
      return ok;
    },
    [sendPasteOrReport],
  );
  // The pane line may change while the keyboard is closed, so each open starts from an empty bar.
  const onInputFocusChange = useCallback((focused: boolean) => {
    setInputFocused(focused);
    onTyped({ type: "clear" });
  }, []);
  const onProxyFocusChange = useCallback((focused: boolean) => {
    setProxyFocused(focused);
    onTyped({ type: "clear" });
  }, []);
  // What was typed at a password prompt also sits in the hidden inputs as IME context: drop it on entering and on
  // leaving, so none of it stays in the page. Only the foreground terminal may reset App's proxy.
  const maskedRef = useRef(false);
  useLayoutEffect(() => {
    if (maskedRef.current === secretPrompt) return;
    maskedRef.current = secretPrompt;
    if (active) invalidateRetainedImeContext(inputRef.current);
    else if (inputRef.current) resetHiddenInput(inputRef.current);
  }, [secretPrompt, active]);
  const openCompose = useCallback(() => {
    setRetryCompose(null);
    flushSync(() => setComposeOpen(true));
  }, []);
  const closeCompose = useCallback((refocusTerminal: boolean) => {
    // Focus first, inside the tap, so iOS keeps the keyboard up for the terminal.
    if (refocusTerminal && !policyRef.current.readOnly) inputRef.current?.focus();
    setComposeOpen(false);
  }, []);

  const [trackedSessionId, setTrackedSessionId] = useState(session.id);
  if (session.id !== trackedSessionId) {
    setTrackedSessionId(session.id);
    setComposeOpen(false);
    setEnsureState("pending");
    setEnsureWarning(null);
    setEnsureError(null);
    setObserveTarget(null);
    setObservationError(null);
  }
  const lastEnsuredSessionIdRef = useRef<string | null>(null);
  const captureWriteAdmission = useCallback(() => {
    const policy = policyRef.current;
    return () =>
      policyRef.current === policy &&
      !policy.readOnly &&
      policy.sessionId === session.id &&
      policy.surface === surface &&
      policy.terminalIndex === terminalIndex;
  }, [session.id, surface, terminalIndex]);

  const uploadPastedImage = useCallback(
    (file: File, canWrite: () => boolean) =>
      canWrite() ? pasteImage(session.id, file, canWrite) : Promise.resolve(null),
    [session.id],
  );

  const focusSelf = useCallback(() => {
    if (policyRef.current.readOnly) return false;
    const ta = inputRef.current;
    if (ta) {
      ta.focus();
      return true;
    }
    return false;
  }, []);

  const ensureRequestRef = useRef<AbortController | null>(null);
  // Policy changes do not erase an already dispatched result. Identity changes and unmounts do.
  useEffect(
    () => () => {
      ensureRequestRef.current?.abort();
      ensureRequestRef.current = null;
      lastEnsuredSessionIdRef.current = null;
    },
    [session.id, surface, terminalIndex],
  );

  // Resolves once this ensure settles; undefined when none was sent.
  const retryEnsure = useCallback((): Promise<void> | undefined => {
    const policy = policyRef.current;
    if (surface === "agent" && recovery) return;
    if (
      policy.readOnly ||
      policy.sessionId !== session.id ||
      policy.surface !== surface ||
      policy.terminalIndex !== terminalIndex ||
      ensureRequestRef.current
    )
      return;
    const controller = new AbortController();
    ensureRequestRef.current = controller;
    setEnsureError(null);
    setEnsureState("pending");
    setEnsureAfterStart(false);
    const sentWhileStarting = startRef.current.status === "Starting";
    const ensure =
      surface === "agent"
        ? ensureSession(session.id, controller.signal)
        : ensureTerminal(session.id, terminalIndex, surface === "paired-container", controller.signal);
    return ensure
      .then((res) => {
        if (controller.signal.aborted) return;
        if (res.ok) {
          lastEnsuredSessionIdRef.current = session.id;
          setEnsureWarning(res.message ?? null);
          setEnsureState("ready");
        } else if (res.error === "lifecycle_busy" && sentWhileStarting) {
          setEnsureAfterStart(true);
        } else {
          setEnsureState("error");
          setEnsureError(res.message ?? "Could not start session.");
          setEnsureRetryable(!isStartRefusal(res.error));
        }
      })
      .finally(() => {
        if (ensureRequestRef.current === controller) ensureRequestRef.current = null;
      });
  }, [session.id, surface, terminalIndex, recovery]);

  // A refused ensure re-runs once the session is unarchived or restored.
  const shelved = !!session.archived_at || !!session.trashed_at;
  useEffect(() => {
    const policy = policyRef.current;
    if (policy.readOnly || policy.errorHeld || startRef.current.awaitingStart) return;
    if (lastEnsuredSessionIdRef.current === policy.sessionId) {
      if (consumePendingTerminalFocus(focusTarget, focusIndex, focusSession)) focusSelf();
      return;
    }
    void retryEnsure();
  }, [
    session.id,
    shelved,
    readOnly,
    errorHeld,
    ensureAfterStart,
    awaitingStart,
    focusSelf,
    focusTarget,
    focusIndex,
    focusSession,
    retryEnsure,
  ]);

  // Drain a pending focus latch once the pane is mounted.
  useEffect(() => {
    // eslint-disable-next-line react-you-might-not-need-an-effect/no-event-handler
    if (readOnly || ensureState !== "ready") return;
    if (consumePendingTerminalFocus(focusTarget, focusIndex, focusSession)) focusSelf();
  }, [ensureState, readOnly, focusSelf, focusTarget, focusIndex, focusSession]);

  // Cmd+` shortcut focuses this terminal when it is the dispatched target.
  useEffect(() => {
    const onFocusEvent = (e: Event) => {
      const detail = (e as CustomEvent<FocusTerminalDetail>).detail;
      if (policyRef.current.readOnly || !focusIntentMatches(detail, focusTarget, focusIndex, focusSession)) return;
      // Latch the request's own target, so an indexless one stays open to any paired view.
      // Taking focus also settles a latched request for this view, so a later drain cannot reapply it.
      if (focusSelf()) consumePendingTerminalFocus(focusTarget, focusIndex, focusSession);
      else setPendingTerminalFocus(focusTarget, detail.terminalIndex, detail.sessionId);
    };
    window.addEventListener(FOCUS_TERMINAL_EVENT, onFocusEvent);
    return () => window.removeEventListener(FOCUS_TERMINAL_EVENT, onFocusEvent);
  }, [focusSelf, focusTarget, focusIndex, focusSession]);

  // Stop then Start leaves a dead pane's closed socket behind. Latch the Start edge until the 4001 close
  // arrives (either order), consume it once so a crash-looping agent cannot retrigger it, and drop it
  // once a healthy replacement socket connects, so a later exit is not auto-restarted. The old socket may still be
  // open when Start lands, so only a false to true edge clears it.
  const prevStatusRef = useRef({ id: session.id, status: session.status });
  const startedRef = useRef(false);
  const wasConnectedRef = useRef(false);
  const sessionActive = isSessionActive(session.status);
  const { paneDead, connected } = live.state;
  useEffect(() => {
    const prev = prevStatusRef.current;
    prevStatusRef.current = { id: session.id, status: session.status };
    if (readOnly || prev.id !== session.id) startedRef.current = false;
    else if (prev.status === "Stopped" && sessionActive) startedRef.current = true;
    if (connected && !wasConnectedRef.current) startedRef.current = false;
    wasConnectedRef.current = connected;
    // eslint-disable-next-line react-you-might-not-need-an-effect/no-event-handler
    if (surface === "agent" && !recovery && paneDead && startedRef.current) {
      startedRef.current = false;
      void retryEnsure();
    }
  }, [session.id, session.status, sessionActive, paneDead, connected, surface, retryEnsure, readOnly, recovery]);

  // Focus MUST be first in the handler so iOS keeps the user-gesture chain and actually shows the keyboard.
  const openKeyboard = useCallback(() => {
    if (policyRef.current.readOnly) return;
    inputRef.current?.focus();
  }, []);
  const closeKeyboard = useCallback(() => {
    inputRef.current?.blur();
    const focused = document.activeElement;
    if (focused instanceof HTMLElement && focused.matches("[data-keyboard-proxy]")) focused.blur();
  }, []);

  if (errorHeld && !recovery) return <SessionErrorPanel session={session} readOnly={readOnly} />;

  if (!readOnly && !recovery && ensureState === "pending") {
    return (
      <div className="flex-1 flex items-center justify-center gap-2 bg-surface-950 text-text-dim">
        <Spinner />
        <span className="text-xs">Starting session...</span>
      </div>
    );
  }

  if (!readOnly && !recovery && ensureState === "error") {
    return (
      <div className="flex-1 flex flex-col items-center justify-center bg-surface-950 gap-2 px-4 text-center">
        <span className="text-xs text-status-error max-w-md break-words">
          {ensureError ?? "Could not start session."}
        </span>
        {ensureRetryable && (
          <button type="button" onClick={() => void retryEnsure()} className={BUTTON_INLINE}>
            Retry
          </button>
        )}
      </div>
    );
  }

  // Keyboard-open lift only.
  const rootStyle = keyboardHeight > 0 ? { paddingBottom: keyboardHeight } : undefined;

  return (
    <div
      className="flex-1 flex flex-col overflow-hidden relative"
      style={rootStyle}
      data-term={dataTerm}
      data-pane-focused={inputFocused || undefined}
    >
      {/* Frame the pane like the TUI does: a faint always-on border marks the box edges and brightens to the teal
         `terminal-active` color when this pane is selected (its input has focus), so on a multi-pane desktop it
         is obvious which box keystrokes go to. */}
      <div
        aria-hidden="true"
        data-pane-frame
        className={`pointer-events-none absolute inset-0 z-10 ring-inset transition-shadow ${
          coarse ? "" : `ring-1 ${inputFocused ? "ring-terminal-active" : "ring-surface-700/40"}`
        }`}
      />

      {recovery && (
        <SessionRecoveryBanner
          key={session.id}
          sessionId={session.id}
          recovery={recovery}
          current={recoveryCurrent && session.recovery != null}
          readOnly={readOnly}
          onAttach={() => {
            const current = session.recovery;
            if (!recoveryCurrent || !current?.actions.attach) {
              setObservationError("The current observation permission is unavailable.");
              return;
            }
            if (!current.expected || !current.observe_expected) {
              setObservationError("No exact terminal observation is available. Refresh the current observation.");
              return;
            }
            setObservationError(null);
            if (observing) live.manualReconnect();
            else
              setObserveTarget({
                sessionId: session.id,
                expected: current.expected,
                observeExpected: current.observe_expected,
              });
          }}
          onRestarted={() => setObserveTarget(null)}
          onRetryOperation={() => {
            const current = session.recovery;
            if (!recoveryCurrent || !current?.actions.retry_operation) return;
            setRetryCompose((previous) => ({
              version: (previous?.version ?? 0) + 1,
              sessionId: session.id,
              expected: current.expected,
            }));
            flushSync(() => setComposeOpen(true));
          }}
        />
      )}
      {observationError && <div role="alert">{observationError}</div>}
      {observing && <div>Observing existing terminal. Use Compose retry for a new operation.</div>}
      <TerminalConnectionBanners
        connected={live.state.connected}
        reconnecting={live.state.reconnecting}
        retryCount={live.state.retryCount}
        maxRetries={live.maxRetries}
        onRetry={reconnect}
        paneDead={live.state.paneDead}
        onRestart={surface === "agent" || readOnly ? undefined : retryEnsure}
        observeAllowed={!recovery || (recoveryCurrent && recovery.actions.attach)}
        paneDeadLabel={surface === "agent" ? "Terminal stream closed" : undefined}
      />

      {(ensureWarning || session.initial_prompt_error) && (
        <div className="absolute left-0 right-0 top-12 z-20 flex flex-col items-center gap-2 px-3 pointer-events-none">
          {ensureWarning && (
            <span className="text-xs text-status-warning bg-surface-900/90 border border-surface-700/60 rounded-full px-4 py-2 max-w-md break-words text-center">
              {ensureWarning}
            </span>
          )}
          {session.initial_prompt_error && (
            <div className="pointer-events-auto bg-surface-900/90 border border-surface-700/60 rounded-2xl px-4 py-2 max-w-md text-center">
              <PromptBlockedNote
                inSession
                label="Initial prompt not sent"
                code={session.initial_prompt_error_code}
                message={session.initial_prompt_error}
                disabled={readOnly}
              />
            </div>
          )}
        </div>
      )}

      <div
        className="flex-1 overflow-hidden bg-[var(--term-bg)] relative"
        // Click-to-type, like every terminal.
        onClick={() => {
          if (coarse) return;
          const sel = window.getSelection();
          if (sel && !sel.isCollapsed) return;
          focusSelf();
        }}
      >
        <MobileLiveTerminal
          frame={live.state.frame}
          readOnly={terminalReadOnly}
          liveStats={live.state.stats}
          transport={live.state.transport}
          armAgentClipboard={armAgentClipboard}
          connected={live.state.connected}
          active={active}
          reading={live.state.reading}
          sendResize={live.sendResize}
          setWindow={live.setWindow}
          setCadence={live.setCadence}
          enterReading={live.enterReading}
          returnToLive={live.returnToLive}
          sendData={sendTyped}
          sendPaste={sendPasteOrReport}
          uploadPastedImage={uploadPastedImage}
          captureWriteAdmission={captureWriteAdmission}
          onTabEscape={escapeTabToTakeControl}
          forwardWheel={live.forwardWheel}
          forwardButton={live.forwardButton}
          ctrlActiveRef={ctrlActiveRef}
          clearCtrl={clearCtrl}
          inputRef={inputRef}
          onInputFocusChange={onInputFocusChange}
          chatStyle={surface === "agent"}
          keyboardOpen={keyboardOpen}
          transientRowHeight={transientRowHeight}
          onTyped={onTyped}
          onProxyFocusChange={onProxyFocusChange}
          inputDescription={coarse ? `Message ${session.title}` : undefined}
        />
        {!terminalReadOnly && coarse && live.state.connected && webSettings.showArrowJoystick && (
          <ArrowJoystick onArrow={sendArrow} />
        )}
      </div>

      <LiveControlStrip
        mode={readOnly ? "read-only" : !recovery && viewOnly && !claiming ? "view-only" : null}
        hold={holdShown}
        ownerKind={live.state.ownerKind}
        lag={live.state.transportReason === "pipe_owned"}
        collapsed={stripCollapsed}
        onTakeControl={takeControl}
        onCollapse={collapseStrip}
        onExpand={expandStrip}
        takeControlRef={takeControlRef}
      />

      {/* Mounted before the socket opens, so the first resize already counts its height. */}
      {!terminalReadOnly && coarse && (
        <TerminalTypingBar
          title={session.title}
          disabled={!live.state.connected}
          waiting={surface === "agent" && session.status === "Waiting"}
          keyboardOpen={inputFocused || proxyFocused}
          typed={typedLine}
          onOpen={openKeyboard}
          onClose={closeKeyboard}
          onCompose={keyRowShown && webSettings.mobileToolbarKeys.includes("compose") ? undefined : openCompose}
          bottomEdge={!keyRowShown}
        />
      )}

      {keyRowShown && (
        <MobileTerminalToolbar
          keys={webSettings.mobileToolbarKeys}
          disabled={!live.state.connected}
          captureWriteAdmission={captureWriteAdmission}
          sendData={sendToolbarKeys}
          sendPaste={sendToolbarPaste}
          onCompose={openCompose}
          secretPrompt={typedLine.masked}
          inputElRef={inputRef}
          keyboardOpen={inputFocused}
          compact={!keyboardOpen && !inputFocused}
          ctrlActive={ctrlActive}
          onCtrlToggle={() => setCtrlActive((v) => !v)}
          onCtrlClear={clearCtrl}
          rowRef={setKeyRowEl}
        />
      )}

      {composeOpen && (
        <TerminalComposeSheet
          key={retryCompose?.version ?? 0}
          draftKey={`${session.id}:${surface}:${terminalIndex}`}
          freshDraft={retryCompose !== null}
          bottomInset={keyboardHeight}
          readOnly={readOnly || !retryComposeAllowed}
          onSubmit={submitCompose}
          onClose={closeCompose}
        />
      )}
    </div>
  );
}
