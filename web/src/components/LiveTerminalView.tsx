import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { flushSync } from "react-dom";
import { useIsCoarsePointer } from "../hooks/useIsCoarsePointer";
import { frameLines, useLiveTerminal } from "../hooks/useLiveTerminal";
import { useMobileKeyboard } from "../hooks/useMobileKeyboard";
import { useMobileKeyBar } from "../lib/mobileKeyBar";
import { visibleToolbarKeys } from "../lib/terminalToolbarKeys";
import { MobileTerminalToolbar } from "./MobileTerminalToolbar";
import { TerminalComposeSheet } from "./TerminalComposeSheet";
import { composeDraftKey, markComposeDraftOpened, useComposeDraftSaved } from "../lib/terminalComposeDrafts";
import { MobileLiveTerminal } from "./MobileLiveTerminal";
import { TerminalTypingBar } from "./TerminalTypingBar";

/** The typing bar's padding above the screen edge with no key row under it, in pixels (index.css). */
function typingBarEdgeGap(): number {
  return parseFloat(getComputedStyle(document.documentElement).getPropertyValue("--typing-bar-edge-gap")) || 0;
}
import { ArrowJoystick } from "./ArrowJoystick";
import { useWebSettings } from "../hooks/useWebSettings";
import {
  invalidateRetainedImeContext,
  invalidateRetainedImeContextWhenIdle,
  resetHiddenInput,
} from "../lib/mobileKeyboardProxy";
import { isSecretPromptAt } from "../lib/secretPrompt";
import { stripAnsi } from "../lib/ansi";
import { usableAgentProfile } from "../lib/agentProfile";
import { highlightsFreeTextOption } from "../lib/freeTextOption";
import { cursorLineIndex } from "../lib/liveMouse";
import { useConnectionBanner, useTerminalConnectionBanner } from "../hooks/useConnectionBanner";
import { TerminalConnectionBanners } from "./TerminalConnectionBanners";
import { SessionRecoveryBanner } from "./acp/SessionBanners";
import { SessionErrorPanel } from "./SessionErrorPanel";
import { Spinner } from "./Dialog";
import { BUTTON_INLINE } from "../lib/surfaces";
import {
  ensureHomeTerminal,
  ensureSession,
  ensureTerminal,
  isStartRefusal,
  pasteImage,
  PasteImageError,
} from "../lib/api";
import { homeShellPane } from "../lib/homeShells";
import { reportError } from "../lib/toastBus";
import { armClipboardWrite, writeClipboard } from "../lib/clipboard";
import type { ArmedClipboardWrite } from "../lib/clipboard";
import type { ShellOwner } from "../lib/pairedShells";
import type { SessionResponse } from "../lib/types";
import {
  FOCUS_TERMINAL_EVENT,
  consumePendingTerminalFocus,
  cancelPendingSessionInputFocus,
  focusIntentMatches,
  setPendingTerminalFocus,
  type FocusTerminalDetail,
} from "../lib/terminalFocus";
import { safeGetItem, safeRemoveItem, safeSetItem } from "../lib/safeStorage";
import { isSessionActive } from "../lib/session";
import { publishLivePane, type LivePaneControl } from "../lib/liveControl";
import { SEND_TERMINAL_KEYS_EVENT, type SendTerminalKeysDetail } from "../lib/terminalKeys";
import { LiveControlStrip } from "./LiveControlStrip";
import { PromptBlockedNote } from "./PromptBlockedNote";

type Props = {
  readOnly: boolean;
  active?: boolean;
  recoveryCurrent?: boolean;
  /** Paired-terminal instance index for the tabbed terminal groups (#2437).
   *  Ignored for the agent surface; 0 is the primary paired shell. */
  terminalIndex?: number;
} & (
  | { surface?: "agent"; session: SessionResponse }
  | { surface: Exclude<LivePaneControl["surface"], "agent">; session: ShellOwner }
);

const UPLOAD_REFUSALS: Record<PasteImageError["reason"], string> = {
  too_large: "images over 5 MiB are refused.",
  unsupported: "only PNG, JPEG, GIF and WebP images are accepted.",
  failed: "the upload failed.",
};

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
  home: { wsPath: "/api/home-terminal/live-ws", focusTarget: "paired" as const, dataTerm: "paired" },
};

function restartGeneration(
  session: SessionResponse,
  previous: SessionResponse,
  pending: number | null,
  attached?: string,
) {
  const { status, lifecycle_generation: generation, lifecycle_reservation: reservation } = session;
  if (reservation && reservation.op !== "launch" && reservation.op !== "capture") return null;
  if (status === "Starting") {
    if (reservation?.op === "launch") return generation;
    return pending ?? previous.lifecycle_generation + 1;
  }
  if (session.agent_launch_at) {
    if (session.agent_launch_at === attached) return null;
    const advanced = generation > previous.lifecycle_generation || previous.lifecycle_reservation?.op === "launch";
    if (advanced && session.agent_launch_at !== previous.agent_launch_at) return generation;
  }
  if (status === "Error") return pending ?? generation + 1;
  if (reservation?.op === "capture" && pending !== null && pending > previous.lifecycle_generation) return null;
  return pending;
}

/** Touch-device agent terminal: chrome around the capture-snapshot live pane (MobileLiveTerminal). */
export function LiveTerminalView(props: Props) {
  const { session, readOnly, active = true, surface = "agent", terminalIndex = 0, recoveryCurrent = false } = props;
  const agent = props.surface === undefined || props.surface === "agent" ? props.session : null;
  const base = SURFACES[surface];
  const { focusTarget, dataTerm } = base;
  // Two docks can each show a paired terminal, so paired focus intents name the one they mean.
  const focusIndex = surface === "agent" ? undefined : terminalIndex;
  const focusSession = session.id;
  // Paired terminals carry their instance index as a query param so the
  // server attaches the right tmux session; the agent surface ignores it.
  const pane = surface === "home" ? `&pane=${encodeURIComponent(homeShellPane(terminalIndex) ?? "null")}` : "";
  const wsPath = surface === "agent" ? base.wsPath : `${base.wsPath}?index=${terminalIndex}${pane}`;
  // Touch-only chrome (the soft-keyboard toolbar and its toggle FAB) is pointless with a physical keyboard, so it
  // stays off fine-pointer devices now that this view also renders on desktop.
  const coarse = useIsCoarsePointer();
  const projection = agent?.recovery;
  const [recoverySnapshot, setRecoverySnapshot] = useState({
    id: session.id,
    projection,
    current: recoveryCurrent,
    diagnostic: projection ?? null,
  });
  if (
    recoverySnapshot.id !== session.id ||
    recoverySnapshot.projection !== projection ||
    recoverySnapshot.current !== recoveryCurrent
  ) {
    setRecoverySnapshot({
      id: session.id,
      projection,
      current: recoveryCurrent,
      diagnostic:
        recoverySnapshot.id === session.id && (projection === undefined || (!recoveryCurrent && projection === null))
          ? recoverySnapshot.diagnostic
          : (projection ?? null),
    });
  }
  const recovery =
    surface === "agent"
      ? (projection ?? (recoverySnapshot.id === session.id ? recoverySnapshot.diagnostic : null))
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
  const errorHeld = errored || (wasErrored && session.status === "Deleting");
  const waitForLaunch =
    wasErrored &&
    (readOnly || ensureState === "ready") &&
    (session.status === "Starting" || !!agent?.lifecycle_reservation);
  if (wasErrored !== errorHeld && !waitForLaunch) setWasErrored(errorHeld);
  const terminalHeld = errorHeld || waitForLaunch;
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
    projection?.actions.attach === true &&
    observeTarget.expected === projection.expected &&
    observeTarget.observeExpected === projection.observe_expected;
  if (observeTarget && !observing) setObserveTarget(null);
  const observationPath = observing
    ? `${base.wsPath}?observe=true&expected=${encodeURIComponent(observeTarget.expected)}&observe_expected=${encodeURIComponent(observeTarget.observeExpected)}`
    : wsPath;
  const clipboardArmRef = useRef<ArmedClipboardWrite | null>(null);
  const receiveAgentClipboard = useCallback(
    (text: string) => {
      const armed = clipboardArmRef.current;
      clipboardArmRef.current = null;
      // A retained terminal still receives socket frames while another Session is shown.
      if (!active) {
        armed?.cancel();
        return;
      }
      if (!armed?.resolve(text)) void writeClipboard(text);
    },
    [active],
  );
  const armAgentClipboard = useCallback(() => {
    if (!active) return;
    clipboardArmRef.current?.cancel();
    clipboardArmRef.current = armClipboardWrite();
  }, [active]);
  // Hiding a terminal, like unmounting one, revokes an outstanding copy gesture.
  useEffect(
    () => () => {
      clipboardArmRef.current?.cancel();
      clipboardArmRef.current = null;
    },
    [active],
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
  const [blockedHold, setBlockedHold] = useState<{ text: string; allowWhileOwner: boolean } | null>(null);
  const holdTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const holdNotice = useCallback((text: string, allowWhileOwner = false) => {
    setBlockedHold({ text, allowWhileOwner });
    if (holdTimerRef.current) clearTimeout(holdTimerRef.current);
    holdTimerRef.current = setTimeout(() => {
      holdTimerRef.current = null;
      setBlockedHold(null);
    }, BLOCKED_HOLD_MS);
  }, []);
  useEffect(
    () => () => {
      if (holdTimerRef.current) clearTimeout(holdTimerRef.current);
    },
    [],
  );
  // Read-only live routes observe existing panes; their backend fences forbid creation, claims and resizing.
  const live = useLiveTerminal(
    observing || (!recovery && readOnly) || (!readOnly && ensureState === "ready") ? session.id : null,
    terminalReadOnly,
    observationPath,
    receiveAgentClipboard,
    clearPipeNoticeDismissal,
    (reason) => {
      if (reason === "unconfirmed") holdNotice("Terminal input was not confirmed.", true);
      else if (reason === "not_owner") holdNotice("Not sent. Take control to type.");
      else holdNotice("Not sent: terminal not connected.");
    },
    agent
      ? {
          errorHeld: !observing && terminalHeld,
          recoveryOnly: recovery !== null && !observing,
          starting: agent.status === "Starting",
          launchAt: agent.agent_launch_at,
        }
      : undefined,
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
  // iOS can drop the keyboard and keep the focus, as after an app switch.
  const typingInTerminal = terminalFocused && (keyboardOpen || !keyboardSeen);
  const showKeyBar = mobileKeyBar === "always" || keyboardOpen || (terminalFocused && !keyboardSeen);
  // Mounted before the socket opens so the first resize counts it. Ctrl shows only while typing; with none
  // left the toolbar renders nothing, so the bar keeps the bottom edge. Always mode keeps a saved Ctrl.
  const toolbarKeys = visibleToolbarKeys(webSettings.mobileToolbarKeys, typingInTerminal, mobileKeyBar === "always");
  // includes() here, not in the bar props: that call makes the compiler reject clearCtrl's memo.
  const toolbarHasCompose = toolbarKeys.includes("compose");
  const keyRowShown = !terminalReadOnly && coarse && showKeyBar && toolbarKeys.length > 0;
  // A hidden toggle is never armed. Hide, OS dismiss, and blur all drop the latch when Ctrl unmounts.
  const ctrlShown = keyRowShown && toolbarKeys.includes("ctrl");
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
  const notOwner = live.state.ownerKnown && !live.state.isOwner;
  // A password prompt ending at the cursor hides Compose. A frame without a reliable cursor keeps the last answer, so
  // a prompt counts until a frame shows it gone.
  const frame = live.state.frame;
  const frameRows = frame?.cursor ? (frame.lines ?? frameLines(frame.content)) : null;
  const [secretPrompt, setSecretPrompt] = useState(false);
  const atSecretPrompt =
    frame?.cursor && frameRows
      ? isSecretPromptAt(frameRows, frame.wrapped, cursorLineIndex(frameRows.length, frame.rows, frame.cursor.y))
      : secretPrompt;
  if (atSecretPrompt !== secretPrompt) setSecretPrompt(atSecretPrompt);
  // Only an Agent waiting on one of its option prompts; read inside Enter's tap, from the screen as drawn.
  const freeText =
    surface === "agent" && session.status === "Waiting"
      ? usableAgentProfile(session.agent_profile).free_text_options
      : null;
  const enterOpensKeyboard = useCallback(() => {
    if (!freeText || !frame) return false;
    const rows = frame.lines ?? frameLines(frame.content);
    const top = Math.max(0, rows.length - frame.rows);
    const wrapped = frame.wrapped?.filter((row) => row >= top).map((row) => row - top);
    return highlightsFreeTextOption(rows.slice(top).map(stripAnsi), freeText, wrapped);
  }, [freeText, frame]);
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
  if (!ctrlShown && ctrlActive) setCtrlActive(false);
  useEffect(() => {
    ctrlActiveRef.current = ctrlActive;
  }, [ctrlActive]);
  const [composeOpen, setComposeOpen] = useState(false);
  const [retryCompose, setRetryCompose] = useState<{
    version: number;
    sessionId: string;
    observeExpected: string;
  } | null>(null);
  const retryComposeAllowed =
    retryCompose === null ||
    (recoveryCurrent &&
      projection?.actions.retry_operation === true &&
      retryCompose.sessionId === session.id &&
      retryCompose.observeExpected === projection.observe_expected);

  const retryWriter = !readOnly && active && !observing && live.canRetryExistingWriter;
  const composeCanSend = retryCompose
    ? retryComposeAllowed && retryWriter
    : !terminalReadOnly && active && live.state.connected && live.state.ownerKnown && live.state.isOwner;
  const viewOnly = !terminalReadOnly && live.state.connected && notOwner;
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
  const banner = useTerminalConnectionBanner(live.state, live.maxRetries);
  const daemonBanner = useConnectionBanner();
  const blockedReason = readOnly
    ? "Not sent: this Daemon is read-only."
    : notOwner
      ? "Not sent. Take control to type."
      : live.state.connected && !live.state.ownerKnown
        ? "Not sent: still connecting."
        : "Not sent: terminal not connected.";
  const noteBlocked = useCallback(() => {
    if (banner === null && daemonBanner === null) holdNotice(blockedReason);
  }, [banner, daemonBanner, blockedReason, holdNotice]);
  // Holding control drops the hold at once: no notice may resize a terminal this tab sizes.
  const holdShown =
    blockedHold !== null &&
    !claiming &&
    banner === null &&
    daemonBanner === null &&
    (blockedHold.allowWhileOwner || readOnly || notOwner || !live.state.connected || !live.state.ownerKnown)
      ? blockedHold.text
      : null;
  const { sendData, sendPaste, submitPaste, submitRecoveryPaste, sendKeysNow, manualReconnect, reconnectAndClaim } =
    live;
  // Automatic redials keep the dismissal; only a reconnect the user asked for brings the notice back.
  const reconnect = useCallback(() => {
    clearPipeNoticeDismissal();
    manualReconnect();
  }, [clearPipeNoticeDismissal, manualReconnect]);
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
      sendDataOrReport(sequence);
    },
    [sendDataOrReport],
  );
  // Keys a menu sends to this Session's agent, such as Cycle mode's Shift+Tab. Never queued: taps during a reconnect
  // would replay together and step the mode several times unseen.
  const socketOpen = live.state.connected;
  useEffect(() => {
    if (surface !== "agent" || terminalReadOnly) return;
    const onKeys = (e: Event) => {
      const detail = (e as CustomEvent<SendTerminalKeysDetail>).detail;
      if (detail.sessionId !== session.id) return;
      if (sendKeysNow(detail.data)) detail.result = true;
      else if (!socketOpen) detail.result = "Not sent: the terminal isn't connected";
      else if (notOwner) detail.result = "Not sent: another window has control";
      else detail.result = "Not sent: the terminal is still connecting";
    };
    window.addEventListener(SEND_TERMINAL_KEYS_EVENT, onKeys);
    return () => window.removeEventListener(SEND_TERMINAL_KEYS_EVENT, onKeys);
  }, [surface, terminalReadOnly, session.id, sendKeysNow, socketOpen, notOwner]);
  // A queued paste goes out only once this tab owns the pane, possibly much later, so Compose never queues and keeps the draft.
  const submitCompose = useCallback(
    (text: string) => {
      if (retryCompose) {
        if (!retryComposeAllowed || !retryWriter) return false;
        const delivery = submitRecoveryPaste(text, retryCompose.observeExpected);
        if (!delivery) return false;
        invalidateRetainedImeContext(inputRef.current);
        return delivery;
      }
      if (terminalReadOnly || !active || !submitPaste(text)) return false;
      invalidateRetainedImeContext(inputRef.current);
      return true;
    },
    [retryCompose, retryComposeAllowed, retryWriter, terminalReadOnly, active, submitRecoveryPaste, submitPaste],
  );
  // Drop the hidden inputs' IME context on entering and leaving a password prompt, so none of it stays in the page.
  // Only the foreground terminal may reset App's proxy.
  const maskedRef = useRef(false);
  useLayoutEffect(() => {
    if (maskedRef.current === secretPrompt) return;
    maskedRef.current = secretPrompt;
    if (active) invalidateRetainedImeContextWhenIdle(inputRef.current);
    else if (inputRef.current) resetHiddenInput(inputRef.current);
  }, [secretPrompt, active]);
  const draftKey = composeDraftKey(session.id, surface, terminalIndex);
  const hasDraft = useComposeDraftSaved(draftKey);
  const openCompose = useCallback(() => {
    markComposeDraftOpened(draftKey);
    setRetryCompose(null);
    flushSync(() => setComposeOpen(true));
  }, [draftKey]);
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
  const { captureSocket } = live;
  const captureWriteAdmission = useCallback(() => {
    const policy = policyRef.current;
    const sameSocket = captureSocket();
    return () =>
      policyRef.current === policy &&
      sameSocket() &&
      !policy.readOnly &&
      policy.sessionId === session.id &&
      policy.surface === surface &&
      policy.terminalIndex === terminalIndex;
  }, [session.id, surface, terminalIndex, captureSocket]);

  const uploadPastedImage = useCallback(
    async (file: File, canWrite: () => boolean) => {
      if (!canWrite()) return null;
      if (surface === "home") {
        reportError(`${file.name || "Image"} not attached: this terminal takes no images.`);
        return null;
      }
      try {
        return await pasteImage(session.id, file, surface, canWrite);
      } catch (e) {
        const reason = e instanceof PasteImageError ? e.reason : "failed";
        reportError(`${file.name || "Image"} not attached: ${UPLOAD_REFUSALS[reason]}`);
        return null;
      }
    },
    [session.id, surface],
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
        : surface === "home"
          ? ensureHomeTerminal(terminalIndex)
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
          if (surface === "agent") cancelPendingSessionInputFocus(session.id);
          setEnsureState("error");
          setEnsureError(
            res.message ?? (surface === "home" ? "Could not start the terminal." : "Could not start session."),
          );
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
    if (lastEnsuredSessionIdRef.current === policy.sessionId) return;
    void retryEnsure();
  }, [session.id, shelved, readOnly, errorHeld, ensureAfterStart, awaitingStart, retryEnsure]);

  // Drain a pending focus latch once the pane is mounted and shown.
  useEffect(() => {
    // eslint-disable-next-line react-you-might-not-need-an-effect/no-event-handler
    if (readOnly || terminalHeld || !active || ensureState !== "ready") return;
    if (consumePendingTerminalFocus(focusTarget, focusIndex, focusSession)) focusSelf();
  }, [ensureState, readOnly, terminalHeld, active, focusSelf, focusTarget, focusIndex, focusSession]);

  // A focus request (Cmd+`, a sidebar select) for this terminal focuses it. A kept hidden view leaves the latch for its activation.
  useEffect(() => {
    if (!active) return;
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
  }, [active, focusSelf, focusTarget, focusIndex, focusSession]);

  const { paneDead, connected, agentLaunchAt, launchAtDial } = live.state;
  const prevStatusRef = useRef({ agent, connected });
  const startedRef = useRef(false);
  const restartAtRef = useRef<number | null>(agent?.status === "Starting" ? agent.lifecycle_generation : null);
  useEffect(() => {
    const { agent: previous, connected: wasConnected } = prevStatusRef.current;
    prevStatusRef.current = { agent, connected };
    const reset = !agent || previous?.id !== agent.id || agent.status === "Stopped";
    const opened = connected && !wasConnected;
    if (reset || readOnly || opened) startedRef.current = false;
    else if (previous.status === "Stopped" && isSessionActive(agent.status)) startedRef.current = true;
    restartAtRef.current = reset
      ? null
      : restartGeneration(agent, previous, restartAtRef.current, agentLaunchAt ?? launchAtDial);
    const restarted =
      agent &&
      restartAtRef.current !== null &&
      agent.lifecycle_generation >= restartAtRef.current &&
      !agent.lifecycle_reservation &&
      (agent.status === "Running" || agent.status === "Waiting" || agent.status === "Idle");
    // eslint-disable-next-line react-you-might-not-need-an-effect/no-event-handler
    if (!recovery && paneDead && (startedRef.current || restarted)) {
      const ensure = startedRef.current;
      startedRef.current = false;
      restartAtRef.current = null;
      if (ensure) void retryEnsure();
      else manualReconnect();
    }
  }, [agent, paneDead, connected, retryEnsure, manualReconnect, readOnly, agentLaunchAt, launchAtDial, recovery]);

  // Focus MUST be first in the handler so iOS keeps the user-gesture chain and actually shows the keyboard.
  const openKeyboard = useCallback(() => {
    if (policyRef.current.readOnly) return;
    const input = inputRef.current;
    // iOS raises no keyboard for an input that kept focus after dropping it, so refocus within the tap.
    if (input && document.activeElement === input) input.blur();
    input?.focus();
  }, []);
  const closeKeyboard = useCallback(() => {
    inputRef.current?.blur();
    const focused = document.activeElement;
    if (focused instanceof HTMLElement && focused.matches("[data-keyboard-proxy]")) focused.blur();
  }, []);

  const building = (surface === "agent" || surface === "paired-container") && !!session.sandbox_image_building;
  const buildProgress = building &&
    (recovery || errorHeld || (!readOnly && ensureState !== "ready") || banner === "exited") && (
      <div
        role="progressbar"
        aria-label="Building the sandbox image"
        className={`${recovery ? "shrink-0 py-2" : "flex-1"} flex items-center justify-center gap-2 bg-surface-950`}
      >
        <Spinner />
        <span className="text-meta text-text-secondary">Building the sandbox image</span>
      </div>
    );
  // Keep the recovery panel and its existing terminal connection visible during a build.
  if (buildProgress && !recovery) return buildProgress;
  if (errorHeld && !recovery) return <SessionErrorPanel session={session} readOnly={readOnly} />;

  if (!recovery && (waitForLaunch || (!readOnly && ensureState === "pending"))) {
    return (
      <div className="flex-1 flex items-center justify-center gap-2 bg-surface-950 text-text-dim">
        <Spinner />
        <span className="text-meta text-text-secondary">
          {surface === "home" ? "Starting terminal..." : "Starting session..."}
        </span>
      </div>
    );
  }

  if (!readOnly && !recovery && ensureState === "error") {
    return (
      <div className="flex-1 flex flex-col items-center justify-center bg-surface-950 gap-2 px-4 text-center">
        <span className="text-xs md:text-meta text-status-error max-w-md break-words">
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

      {buildProgress}
      {recovery && (
        <SessionRecoveryBanner
          key={session.id}
          sessionId={session.id}
          recovery={recovery}
          current={recoveryCurrent && projection != null}
          readOnly={readOnly}
          buildingImage={building}
          onAttach={() => {
            const current = projection;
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
          onRetryOperation={
            retryWriter
              ? () => {
                  const current = projection;
                  const observeExpected = current?.observe_expected;
                  if (!recoveryCurrent || !current?.actions.retry_operation || !observeExpected) return;
                  setRetryCompose((previous) => ({
                    version: (previous?.version ?? 0) + 1,
                    sessionId: session.id,
                    observeExpected,
                  }));
                  flushSync(() => setComposeOpen(true));
                }
              : undefined
          }
        />
      )}
      {observationError && <div role="alert">{observationError}</div>}
      {observing && <div>Observing existing terminal read-only.</div>}
      {recovery?.actions.retry_operation && !readOnly && !retryWriter && (
        <p className="px-4 py-2 text-xs text-text-secondary">
          Retry needs an existing terminal connection with control.
        </p>
      )}
      <TerminalConnectionBanners
        banner={banner}
        exitedText={surface !== "agent" ? "Shell ended" : recovery ? "Terminal stream closed" : "Agent exited"}
        onRetry={reconnect}
        onRestart={terminalReadOnly ? undefined : retryEnsure}
        observeAllowed={!recovery || observing}
      />

      {(ensureWarning || session.initial_prompt_error) && (
        <div className="absolute left-0 right-0 top-12 z-20 flex flex-col items-center gap-2 px-3 pointer-events-none">
          {ensureWarning && (
            <span className="text-xs md:text-meta text-status-warning-text bg-surface-900/90 border border-surface-700/60 rounded-full px-4 py-2 max-w-md break-words text-center">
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
          isOwner={live.state.isOwner}
          active={active}
          reading={live.state.reading}
          sendResize={live.sendResize}
          setWindow={live.setWindow}
          setCadence={live.setCadence}
          enterReading={live.enterReading}
          returnToLive={live.returnToLive}
          sendData={sendDataOrReport}
          sendPaste={sendPasteOrReport}
          uploadPastedImage={uploadPastedImage}
          captureWriteAdmission={captureWriteAdmission}
          onTabEscape={escapeTabToTakeControl}
          forwardWheel={live.forwardWheel}
          forwardButton={live.forwardButton}
          ctrlActiveRef={ctrlActiveRef}
          clearCtrl={clearCtrl}
          inputRef={inputRef}
          onInputFocusChange={setInputFocused}
          chatStyle={surface === "agent"}
          keyboardOpen={keyboardOpen}
          transientRowHeight={transientRowHeight}
          onProxyFocusChange={setProxyFocused}
          inputDescription={coarse ? `Message ${session.title}` : undefined}
        />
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
          keyboardOpen={typingInTerminal}
          secretPrompt={secretPrompt}
          onOpen={openKeyboard}
          onClose={closeKeyboard}
          onCompose={keyRowShown && toolbarHasCompose ? undefined : openCompose}
          joystick={
            webSettings.showArrowJoystick ? (
              // Same rule as the key row: a hidden terminal stays mounted, so going inactive ends a drag in progress.
              <ArrowJoystick onArrow={sendArrow} disabled={!live.state.connected || !active} />
            ) : undefined
          }
          hasDraft={hasDraft}
          bottomEdge={!keyRowShown}
        />
      )}

      {keyRowShown && (
        <MobileTerminalToolbar
          keys={toolbarKeys}
          // A hidden terminal stays mounted, so going inactive must end a hold in progress too.
          disabled={!live.state.connected || !active}
          captureWriteAdmission={captureWriteAdmission}
          sendData={sendDataOrReport}
          sendPaste={sendPasteOrReport}
          onCompose={openCompose}
          hasDraft={hasDraft}
          secretPrompt={secretPrompt}
          inputElRef={inputRef}
          keyboardOpen={inputFocused}
          compact={!keyboardOpen && !inputFocused}
          ctrlActive={ctrlActive}
          onCtrlToggle={() => setCtrlActive((v) => !v)}
          onCtrlClear={clearCtrl}
          enterOpensKeyboard={enterOpensKeyboard}
          rowRef={setKeyRowEl}
        />
      )}

      {composeOpen && (
        <TerminalComposeSheet
          key={retryCompose?.version ?? 0}
          draftKey={draftKey}
          title={session.title}
          freshDraft={retryCompose !== null}
          bottomInset={keyboardHeight}
          readOnly={readOnly || !retryComposeAllowed || (retryCompose ? !retryWriter : terminalReadOnly)}
          secretPrompt={secretPrompt}
          active={active}
          onSubmit={submitCompose}
          notSentReason={retryCompose ? "Not sent: existing terminal control is unavailable." : blockedReason}
          canSend={composeCanSend}
          onClose={closeCompose}
        />
      )}
    </div>
  );
}
