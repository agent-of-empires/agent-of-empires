// Voice mode for a structured session: a hands-free call loop over the browser's
// speech APIs. Speech is sent once the speaker pauses, and only the filtered
// prose of the finished turn is spoken.

import { useCallback, useEffect, useRef, useState } from "react";
import { Check, Mic, Volume2, X } from "lucide-react";

import { subscribeQueueDrops, type PromptSendOutcome } from "../../hooks/useAcpSession";
import type { ActivityRow, Approval, ApprovalDecision, ApprovalOptionKind } from "../../lib/acpTypes";
import { initialVoiceState, voiceTransition, type VoiceAction, type VoiceEvent } from "../../lib/voiceLoop";
import { recognitionCtor, type SpeechRecognitionLike } from "../../lib/voiceSupport";
import { holdScreenWakeLock } from "../../lib/wakeLock";
import { promptTurn } from "../../lib/voiceScript";
import { fetchSettings } from "../../lib/api";
import { onSettingsChanged } from "../../lib/settingsEvents";
import { playSoundFor } from "../../lib/soundPlayer";
import { usePersistedFlag } from "../usePersistedFlag";

const AUTO_SEND_FLAG = "aoe:voice-auto-send:v1";

// Speech engines finalize a phrase at every pause, so a short pause mid-sentence
// must not send; this waits for the speaker to actually stop.
const QUIET_MS = 1500;

function recognitionErrorCopy(error: string): string {
  switch (error) {
    case "not-allowed":
    case "service-not-allowed":
      return "Microphone access is blocked. Allow it in the browser settings and try again.";
    case "audio-capture":
      return "No microphone is available.";
    case "network":
      return "Speech recognition lost its network connection.";
    default:
      return `Speech recognition failed (${error}).`;
  }
}

function speechLanguage(): string {
  return navigator.language || document.documentElement.lang || "en-US";
}

/** Joins the pieces of a heard phrase, so no double space shows where one ended. */
function joinWords(...parts: string[]): string {
  return parts
    .map((part) => part.trim())
    .filter(Boolean)
    .join(" ");
}

/** Lowercase words only, so an exact option name or answer can be compared. */
function normalizePhrase(text: string): string {
  return text
    .toLowerCase()
    .replace(/[.,!?;:]+/g, " ")
    .replace(/\s+/g, " ")
    .trim();
}

interface ApprovalAnswer {
  decision: ApprovalDecision;
  optionId?: string;
}

/** The answer a spoken phrase clearly gives, or null when it is ambiguous or negated. */
function approvalAnswer(approval: Approval, text: string): ApprovalAnswer | null {
  const phrase = normalizePhrase(text);
  if (!phrase) return null;
  const options = approval.options ?? [];
  if (approval.choice) {
    const matches = options.filter(
      (candidate) => normalizePhrase(candidate.name) === phrase || normalizePhrase(candidate.option_id) === phrase,
    );
    const option = matches.length === 1 ? matches[0] : undefined;
    return option ? { decision: "Allow", optionId: option.option_id } : null;
  }
  const pick = (kind: ApprovalOptionKind): ApprovalAnswer | null => {
    const matches = options.filter((candidate) => candidate.kind === kind);
    const option = matches.length === 1 ? matches[0] : undefined;
    return option ? { decision: "Allow", optionId: option.option_id } : null;
  };
  const standard = ["always", "allow always", "always allow"].includes(phrase)
    ? "always"
    : ["allow", "allow once", "yes", "approve", "ok", "okay"].includes(phrase)
      ? "allow"
      : ["deny always", "deny all"].includes(phrase)
        ? "denyAlways"
        : ["deny", "deny once", "no", "reject"].includes(phrase)
          ? "deny"
          : null;
  if (standard) {
    if (options.length === 0) {
      if (standard === "always") return { decision: "AllowAlways" };
      if (standard === "allow") return { decision: "Allow" };
      return { decision: "Deny" };
    }
    if (standard === "always") return pick("allow_always");
    if (standard === "allow") return pick("allow_once");
    if (standard === "denyAlways") return pick("reject_always");
    const once = pick("reject_once");
    if (once) return once;
    const exactReject = options.filter(
      (candidate) =>
        candidate.kind.startsWith("reject") &&
        (normalizePhrase(candidate.name) === phrase || normalizePhrase(candidate.option_id) === phrase),
    );
    if (exactReject.length === 1 && exactReject[0]) {
      return { decision: "Allow", optionId: exactReject[0].option_id };
    }
    const rejects = options.filter((candidate) => candidate.kind.startsWith("reject"));
    if (rejects.length === 0) return { decision: "Deny" };
    return pick("reject_always");
  }
  const exact = options.filter(
    (candidate) => normalizePhrase(candidate.name) === phrase || normalizePhrase(candidate.option_id) === phrase,
  );
  if (exact.length === 1 && exact[0]?.kind.startsWith("reject")) {
    return { decision: "Allow", optionId: exact[0].option_id };
  }
  return null;
}

function approvalInstructions(approval: Approval): string {
  return approval.choice && approval.options?.length ? "Say the answer you want." : "Say allow, deny, or always.";
}

const SEND_FAILED = "Could not send the command. Check the session and try again.";
const COMMAND_REMOVED = "The queued command was removed, so voice mode stopped.";

interface Props {
  sessionId: string;
  /** The transcript as it stands; the reply is read from it after the turn. */
  activity: ActivityRow[];
  turnActive: boolean;
  /** Why voice cannot start (offline, blocked, read-only), or null when it can. */
  disabledReason?: string | null;
  /** False while this session's view is covered or retained but not shown. */
  active?: boolean;
  /** The session's last action error. Only one that appears after this command's row lands
   *  belongs to its turn; an earlier turn's failure is already on the banner. */
  sessionError?: string | null;
  /** Sends the confirmed command through the same path as the composer, resolving with the
   *  id it was submitted under, or with the reason nothing was submitted. */
  onSend: (text: string) => PromptSendOutcome | Promise<PromptSendOutcome>;
  /** Pending approvals for this session; voice mode speaks and resolves them hands-free. */
  approvals?: Approval[];
  /** Resolve a pending approval; mirrors the card's resolver. */
  resolveApproval?: (nonce: string, decision: ApprovalDecision, optionId?: string) => Promise<void>;
  onClose: () => void;
}

const PHASE_COPY = {
  listening: "Listening. Speak, and it sends when you pause.",
  listeningManual: "Listening. Say what you need.",
  confirming: "Send this command?",
  waiting: "Waiting for the agent to finish the turn.",
  speaking: "Reading the answer.",
} as const;

/** What a settled send left to follow: the row it lands under, and whether it waits for a turn. */
interface SentCommand {
  promptId: string;
  queued: boolean;
}

export function VoiceMode({
  sessionId,
  activity,
  turnActive,
  disabledReason,
  active = true,
  sessionError = null,
  approvals = [],
  resolveApproval,
  onSend,
  onClose,
}: Props) {
  const [state, setState] = useState(initialVoiceState);
  const [sent, setSent] = useState<SentCommand | null>(null);
  const [autoSend, toggleAutoSend] = usePersistedFlag(AUTO_SEND_FLAG, true);
  const autoSendRef = useRef(autoSend);
  const activeRef = useRef(active);
  const stateRef = useRef(state);
  const recognitionRef = useRef<SpeechRecognitionLike | null>(null);
  const wantListeningRef = useRef(false);
  const speakingRef = useRef(false);
  const quietTimerRef = useRef<number | null>(null);
  /** The session was busy while this command waited, which can happen before its id arrives. */
  const busyWhileWaitingRef = useRef(false);
  /** This command's own prompt row was on screen while the session was busy. */
  const busyAfterLandingRef = useRef(false);
  const landedRef = useRef(false);
  const landedLengthRef = useRef(0);
  const errorAtLandingRef = useRef<string | null>(null);
  const sameTurnIdsRef = useRef<Set<string>>(new Set());
  /** Queue rows removed since the send, which can include this command before its id arrives. */
  const droppedIdsRef = useRef<Set<string>>(new Set());
  const settledTextRef = useRef("");
  const sessionTextRef = useRef("");
  const chunksRef = useRef<string[]>([]);
  const chunkIndexRef = useRef(0);
  const voiceRef = useRef("");
  /** Nonce of the approval voice mode is listening to answer, or null. */
  const mountedRef = useRef(true);
  const approvingRef = useRef<string | null>(null);
  /** Nonce whose approval announcement was started. */
  const announcedApprovalRef = useRef<string | null>(null);
  const submittingApprovalRef = useRef<string | null>(null);
  const approvalSpeechRef = useRef(false);
  const approvalTimerRef = useRef<number | null>(null);
  const approvalTextRef = useRef("");
  const approvalCarriedRef = useRef("");
  const approvalNonceRef = useRef<string | null>(null);
  const approvalResultStartRef = useRef(0);
  const lastResultCountRef = useRef(0);
  const approvalsRef = useRef<Approval[]>(approvals);
  const resolveApprovalRef = useRef(resolveApproval);
  const deferredSpeechRef = useRef<string[] | null>(null);
  const applyRef = useRef<(event: VoiceEvent) => void>(() => {});
  const runActionRef = useRef<(action: VoiceAction) => void>(() => {});
  const syncApprovalRef = useRef<() => void>(() => {});
  const suspendRef = useRef<() => void>(() => {});
  const resumeRef = useRef<() => void>(() => {});

  /** Speech and the microphone run only while the panel is actually on screen. */
  const canPlayAudio = () => activeRef.current && document.visibilityState !== "hidden";
  const isEnded = () => stateRef.current.phase === "ended";

  /** Throws away a command the user declined, so it is not prefixed to the next one. */
  const resetTranscript = () => {
    settledTextRef.current = "";
    sessionTextRef.current = "";
  };

  const disarmQuietTimer = () => {
    if (quietTimerRef.current !== null) {
      window.clearTimeout(quietTimerRef.current);
      quietTimerRef.current = null;
    }
  };

  const armQuietTimer = () => {
    disarmQuietTimer();
    if (!autoSendRef.current) return;
    quietTimerRef.current = window.setTimeout(() => {
      quietTimerRef.current = null;
      applyRef.current({ kind: "settle" });
    }, QUIET_MS);
  };

  const clearApprovalTimer = () => {
    if (approvalTimerRef.current !== null) {
      window.clearTimeout(approvalTimerRef.current);
      approvalTimerRef.current = null;
    }
  };

  const disarmApprovalTimer = () => {
    clearApprovalTimer();
    approvalTextRef.current = "";
    approvalNonceRef.current = null;
  };

  const apply = (event: VoiceEvent) => {
    const previous = stateRef.current;
    const { state: next, actions } = voiceTransition(previous, event, { autoSend: autoSendRef.current });
    stateRef.current = next;
    setState(next);
    if (next.phase === "waiting" && previous.phase !== "waiting") {
      void playSoundFor("waiting", { sessionIds: [sessionId], activeSessionId: () => sessionId });
    }
    for (const action of actions) runActionRef.current(action);
  };

  const stopSpeaking = () => {
    speakingRef.current = false;
    deferredSpeechRef.current = null;
    window.speechSynthesis?.cancel();
  };

  /** Sets the language and the chosen voice, when this browser has that voice. */
  const configureUtterance = useCallback(
    (utterance: SpeechSynthesisUtterance, synth: SpeechSynthesis, language: string) => {
      utterance.lang = language;
      utterance.rate = 1.05;
      const wanted = voiceRef.current;
      if (!wanted) return;
      const voices = typeof synth.getVoices === "function" ? synth.getVoices() : [];
      const match = voices.find((voice) => voice.name === wanted);
      if (match) {
        utterance.voice = match;
        utterance.lang = match.lang;
      }
    },
    [],
  );

  /** Speaks one short line without touching the reply's own playback state. */
  const speakText = useCallback(
    (text: string, onDone?: () => void) => {
      if (!("speechSynthesis" in window) || typeof SpeechSynthesisUtterance === "undefined") {
        onDone?.();
        return;
      }
      if (!canPlayAudio()) {
        onDone?.();
        return;
      }
      const synth = window.speechSynthesis;
      const utterance = new SpeechSynthesisUtterance(text);
      configureUtterance(utterance, synth, speechLanguage());
      if (onDone) {
        utterance.onend = onDone;
        utterance.onerror = onDone;
      }
      synth.speak(utterance);
    },
    [configureUtterance],
  );

  const speak = (chunks: string[]) => {
    if (!("speechSynthesis" in window) || typeof SpeechSynthesisUtterance === "undefined") {
      // Without playback the loop still moves on to the next command.
      applyRef.current({ kind: "speech-finished" });
      return;
    }
    chunksRef.current = chunks;
    chunkIndexRef.current = 0;
    // A hidden page or a covered session must not talk; the reply waits for the panel.
    if (!canPlayAudio()) {
      deferredSpeechRef.current = chunks;
      return;
    }
    deferredSpeechRef.current = null;
    speakingRef.current = true;
    const synth = window.speechSynthesis;
    const language = speechLanguage();
    const speakAt = (index: number) => {
      if (!speakingRef.current) return;
      chunkIndexRef.current = index;
      const chunk = chunks[index];
      if (chunk === undefined) {
        speakingRef.current = false;
        applyRef.current({ kind: "speech-finished" });
        return;
      }
      const utterance = new SpeechSynthesisUtterance(chunk);
      configureUtterance(utterance, synth, language);
      utterance.onend = () => speakAt(index + 1);
      // A failed chunk must not strand the loop before its last chunk.
      utterance.onerror = () => speakAt(index + 1);
      synth.speak(utterance);
    };
    speakAt(0);
  };

  /** Stops the current recognition session and discards its results. */
  const resetRecognition = () => {
    wantListeningRef.current = false;
    recognitionRef.current?.abort();
    recognitionRef.current = null;
    disarmQuietTimer();
    disarmApprovalTimer();
    approvalCarriedRef.current = "";
    approvalResultStartRef.current = 0;
    lastResultCountRef.current = 0;
  };

  const listen = () => {
    // Off screen the microphone stays shut; resumeAudio opens it on the way back.
    if (!canPlayAudio()) return;
    wantListeningRef.current = true;
    const Ctor = recognitionCtor();
    if (!Ctor) {
      applyRef.current({
        kind: "error",
        message: "Voice mode needs a browser with the Web Speech API, such as Chrome or Safari.",
      });
      return;
    }
    let recognition = recognitionRef.current;
    if (!recognition) {
      recognition = new Ctor();
      recognition.continuous = true;
      recognition.interimResults = true;
      recognition.lang = speechLanguage();
      approvalResultStartRef.current = 0;
      lastResultCountRef.current = 0;
      recognition.onresult = (event) => {
        if (recognitionRef.current !== recognition) return;
        lastResultCountRef.current = event.results.length;
        // While an approval is pending, a recognized phrase answers it instead of
        // becoming a command.
        if (approvingRef.current) {
          let settledText = "";
          let provisionalText = "";
          for (let i = approvalResultStartRef.current; i < event.results.length; i += 1) {
            const result = event.results[i];
            if (!result) continue;
            if (result.isFinal) settledText += result[0].transcript;
            else provisionalText += result[0].transcript;
          }
          const pendingSuffix = provisionalText.trim().length > 0;
          const last = event.results[event.results.length - 1];
          const settled = !pendingSuffix && Boolean(last?.isFinal) && settledText.trim().length > 0;
          if (!settled) {
            clearApprovalTimer();
            return;
          }
          const nonce = approvingRef.current;
          approvalNonceRef.current = nonce;
          approvalTextRef.current = joinWords(approvalCarriedRef.current, settledText);
          clearApprovalTimer();
          approvalTimerRef.current = window.setTimeout(() => {
            approvalTimerRef.current = null;
            const target = approvalNonceRef.current;
            const text = approvalTextRef.current;
            approvalNonceRef.current = null;
            approvalTextRef.current = "";
            approvalCarriedRef.current = "";
            if (target && text && mountedRef.current && !isEnded()) {
              void handleApprovalAnswer(target, text);
            }
          }, QUIET_MS);
          return;
        }
        // A result can land after the command was sent; it belongs to no command.
        if (stateRef.current.phase !== "listening") return;
        // A recognition session carries the whole utterance, so it is joined as a
        // whole; a pause mid-sentence must not truncate the command.
        let settledText = "";
        let provisionalText = "";
        for (let i = 0; i < event.results.length; i += 1) {
          const result = event.results[i];
          if (!result) continue;
          if (result.isFinal) settledText += result[0].transcript;
          else provisionalText += result[0].transcript;
        }
        sessionTextRef.current = settledText;
        const command = joinWords(settledTextRef.current, settledText);
        const shown = joinWords(command, provisionalText);
        if (!shown) return;
        // Only words the engine finalized may become the command, and only when the shown
        // phrase has no provisional suffix left: sending the finalized prefix would run what
        // the user cannot see the end of.
        const pendingSuffix = provisionalText.trim().length > 0;
        const result = event.results[event.results.length - 1];
        const settled = !pendingSuffix && Boolean(result?.isFinal) && command.length > 0;
        applyRef.current({ kind: "heard", text: settled ? command : shown, final: settled });
        if (settled) armQuietTimer();
        else disarmQuietTimer();
      };
      recognition.onerror = (event) => {
        if (recognitionRef.current !== recognition) return;
        // Silence and a deliberate stop are not failures.
        if (event.error === "no-speech" || event.error === "aborted") return;
        applyRef.current({ kind: "error", message: recognitionErrorCopy(event.error) });
      };
      recognition.onend = () => {
        if (recognitionRef.current !== recognition) return;
        // Each recognition session starts an empty transcript, so what it settled
        // is kept; otherwise a restart mid-utterance drops the first half. A session
        // that ended because the command was sent keeps nothing for the next one.
        if (sessionTextRef.current && stateRef.current.phase === "listening") {
          settledTextRef.current = `${settledTextRef.current} ${sessionTextRef.current}`.trim();
          sessionTextRef.current = "";
        }
        if (approvingRef.current !== null && approvalTextRef.current) {
          approvalCarriedRef.current = approvalTextRef.current;
        }
        // A session the loop stopped on purpose (close, a covered panel, a send) settles
        // nothing: taking its half-heard words as the phrase would send what the user
        // never finished. The finalized words above still survive for the next command.
        if (!wantListeningRef.current) return;
        // The session can end before the engine finalizes its last words. Offer what is on
        // screen for review instead of keeping a candidate that is only its prefix.
        if (stateRef.current.phase === "listening") {
          const { heard, candidate } = stateRef.current;
          if (heard && heard !== candidate) applyRef.current({ kind: "unfinished" });
        }
        if (wantListeningRef.current && (stateRef.current.phase === "listening" || approvingRef.current !== null)) {
          try {
            recognition?.start();
          } catch {
            // The engine can be mid-restart; the next end retries.
          }
        }
      };
      recognitionRef.current = recognition;
    }
    try {
      recognition.start();
    } catch {
      // Already listening.
    }
  };

  const finishApprovalSpeech = () => {
    approvalSpeechRef.current = false;
    if (!mountedRef.current) return;
    syncApprovalRef.current();
    if (
      stateRef.current.phase === "listening" &&
      !approvingRef.current &&
      !approvalSpeechRef.current &&
      approvalsRef.current.length === 0 &&
      activeRef.current
    ) {
      runActionRef.current({ kind: "start-listening" });
      if (stateRef.current.candidate && stateRef.current.heard === stateRef.current.candidate) armQuietTimer();
    }
  };

  const syncApproval = () => {
    if (!mountedRef.current || isEnded()) return;
    const pending = approvalsRef.current;
    const first = pending[0];
    const target = approvingRef.current;
    if (target && pending.some((approval) => approval.nonce === target)) {
      if (announcedApprovalRef.current === target || submittingApprovalRef.current === target) {
        if (
          announcedApprovalRef.current === target &&
          !submittingApprovalRef.current &&
          !approvalSpeechRef.current &&
          activeRef.current &&
          canPlayAudio() &&
          !wantListeningRef.current &&
          recognitionRef.current === null
        ) {
          runActionRef.current({ kind: "start-listening" });
        }
        return;
      }
    }
    if (!first) {
      const hadTarget = approvingRef.current !== null || announcedApprovalRef.current !== null;
      approvingRef.current = null;
      announcedApprovalRef.current = null;
      if (hadTarget) {
        resetRecognition();
        if (stateRef.current.phase === "listening" && activeRef.current && canPlayAudio()) {
          runActionRef.current({ kind: "start-listening" });
          if (stateRef.current.candidate && stateRef.current.heard === stateRef.current.candidate) {
            armQuietTimer();
          }
        }
      }
      return;
    }
    if (submittingApprovalRef.current || approvalSpeechRef.current) return;
    if (!activeRef.current || !canPlayAudio()) return;
    if (announcedApprovalRef.current === first.nonce) return;
    approvingRef.current = null;
    announcedApprovalRef.current = first.nonce;
    const label = first.tool_call?.name ? first.tool_call.name : "approval";
    void playSoundFor("approval", { sessionIds: [sessionId], activeSessionId: () => sessionId });
    resetRecognition();
    if (first.destructive) {
      approvalSpeechRef.current = true;
      speakText(`Approval needed: ${label}. Answer this one on the card.`, finishApprovalSpeech);
      return;
    }
    approvingRef.current = first.nonce;
    approvalSpeechRef.current = true;
    speakText(`Approval needed: ${label}. ${approvalInstructions(first)}`, finishApprovalSpeech);
  };

  const handleApprovalAnswer = async (nonce: string, text: string) => {
    if (!mountedRef.current || isEnded()) return;
    const resolve = resolveApprovalRef.current;
    if (!resolve || approvingRef.current !== nonce || submittingApprovalRef.current) return;
    const approval = approvalsRef.current.find((candidate) => candidate.nonce === nonce);
    if (!approval) return;
    const answer = approvalAnswer(approval, text);
    if (!answer) {
      resetRecognition();
      approvalSpeechRef.current = true;
      speakText(approvalInstructions(approval), finishApprovalSpeech);
      return;
    }
    submittingApprovalRef.current = nonce;
    resetRecognition();
    try {
      await resolve(nonce, answer.decision, answer.optionId);
      if (!mountedRef.current || isEnded()) {
        submittingApprovalRef.current = null;
        return;
      }
      approvalsRef.current = approvalsRef.current.filter((candidate) => candidate.nonce !== nonce);
      if (approvingRef.current === nonce) approvingRef.current = null;
      if (announcedApprovalRef.current === nonce) announcedApprovalRef.current = null;
      submittingApprovalRef.current = null;
      approvalSpeechRef.current = true;
      speakText("Approval closed.", finishApprovalSpeech);
    } catch {
      submittingApprovalRef.current = null;
      if (!mountedRef.current || isEnded()) return;
      approvalSpeechRef.current = true;
      speakText("Could not submit the answer.", finishApprovalSpeech);
    }
  };

  const runAction = (action: VoiceAction) => {
    switch (action.kind) {
      case "start-listening":
        listen();
        return;
      case "stop-listening":
        wantListeningRef.current = false;
        recognitionRef.current?.stop();
        return;
      case "send":
        setSent(null);
        busyWhileWaitingRef.current = false;
        busyAfterLandingRef.current = false;
        landedRef.current = false;
        landedLengthRef.current = 0;
        errorAtLandingRef.current = null;
        sameTurnIdsRef.current.clear();
        droppedIdsRef.current.clear();
        settledTextRef.current = "";
        sessionTextRef.current = "";
        // The id is the only way to tell this command's row from another client's, so the
        // loop waits for it rather than for the words it heard. A refusal settles here, not
        // later on the session banner, which can carry another turn's failure.
        void Promise.resolve(onSend(action.text)).then(
          (outcome) => {
            // A send that may still run is not followed either: its turn may never come.
            if (outcome.kind !== "accepted") {
              applyRef.current({ kind: "error", message: outcome.message ?? SEND_FAILED });
              return;
            }
            setSent({ promptId: outcome.promptId, queued: outcome.queued });
          },
          () => applyRef.current({ kind: "error", message: SEND_FAILED }),
        );
        return;
      case "speak":
        speak(action.chunks);
        return;
      case "stop-speaking":
        stopSpeaking();
        return;
    }
  };

  /** Stop the microphone and the voice without losing the turn in progress. */
  const suspendAudio = () => {
    wantListeningRef.current = false;
    disarmQuietTimer();
    disarmApprovalTimer();
    recognitionRef.current?.abort();
    approvalSpeechRef.current = false;
    announcedApprovalRef.current = null;
    if (speakingRef.current) {
      // Keep what has not been read so the reply resumes when the panel returns.
      deferredSpeechRef.current = chunksRef.current.slice(chunkIndexRef.current);
      speakingRef.current = false;
    }
    window.speechSynthesis?.cancel();
  };

  const resumeAudio = () => {
    // Back on screen only: a covered panel keeps its phrase and its reply for later.
    if (!canPlayAudio()) return;
    syncApprovalRef.current();
    if (stateRef.current.phase === "listening") {
      if (approvingRef.current || approvalSpeechRef.current) return;
      if (!wantListeningRef.current) runActionRef.current({ kind: "start-listening" });
      // Suspending canceled the quiet timer, so a phrase already heard would wait
      // for words that may never come. Settle it again now that it is on screen,
      // unless a provisional suffix is showing: the finalized prefix alone is not
      // the phrase the user saw.
      if (stateRef.current.candidate) {
        if (!autoSendRef.current) applyRef.current({ kind: "settle" });
        else if (stateRef.current.heard === stateRef.current.candidate) armQuietTimer();
      }
      return;
    }
    const chunks = deferredSpeechRef.current;
    if (stateRef.current.phase === "speaking" && chunks && chunks.length > 0) {
      deferredSpeechRef.current = null;
      speak(chunks);
    }
  };

  // The read-aloud voice is a Daemon setting; read it again after a settings save.
  useEffect(() => {
    let alive = true;
    const load = () => {
      void fetchSettings().then((settings) => {
        if (!alive) return;
        const raw = settings?.sound?.browser_voice;
        voiceRef.current = typeof raw === "string" ? raw : "";
      });
    };
    load();
    const stop = onSettingsChanged(load);
    return () => {
      alive = false;
      stop();
    };
  }, []);

  // Speech handlers outlive a render, so they read the latest callbacks from here.
  useEffect(() => {
    applyRef.current = apply;
    runActionRef.current = runAction;
    syncApprovalRef.current = syncApproval;
    suspendRef.current = suspendAudio;
    resumeRef.current = resumeAudio;
    autoSendRef.current = autoSend;
    activeRef.current = active;
    approvalsRef.current = approvals;
    resolveApprovalRef.current = resolveApproval;
  });

  // A call keeps the screen on; the browser still drops the lock when the page
  // hides, so this is an unlock prompt, not a guarantee.
  const holdLock = active && state.phase !== "ended";
  useEffect(() => {
    if (!holdLock) return;
    return holdScreenWakeLock();
  }, [holdLock]);

  useEffect(() => {
    if (disabledReason) {
      applyRef.current({ kind: "error", message: disabledReason });
      return;
    }
    if (stateRef.current.phase === "listening") runActionRef.current({ kind: "start-listening" });
    return () => {
      wantListeningRef.current = false;
      disarmQuietTimer();
      if (approvalTimerRef.current !== null) {
        window.clearTimeout(approvalTimerRef.current);
        approvalTimerRef.current = null;
      }
      approvalTextRef.current = "";
      approvalNonceRef.current = null;
      recognitionRef.current?.abort();
      stopSpeaking();
    };
    // The loop runs for the life of the panel; only a reason change re-arms it.
  }, [disabledReason]);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (approvalTimerRef.current !== null) window.clearTimeout(approvalTimerRef.current);
    };
  }, []);

  // A covered or retained session keeps its view mounted, so it has to be silenced
  // explicitly rather than relying on the browser.
  useEffect(() => {
    if (!active) suspendRef.current();
    else resumeRef.current();
  }, [active, disabledReason]);

  // Speak and answer pending approvals by voice. Approvals arrive from the daemon's
  // session state, not from an event here.
  useEffect(() => {
    syncApprovalRef.current();
  }, [approvals, active, sessionId]);

  useEffect(() => {
    const onVisibility = () => {
      if (document.visibilityState === "hidden") suspendRef.current();
      else resumeRef.current();
    };
    document.addEventListener("visibilitychange", onVisibility);
    return () => document.removeEventListener("visibilitychange", onVisibility);
  }, []);

  // Turning auto-send off while a phrase is pending hands it back for review
  // instead of letting the armed timer send it unseen.
  useEffect(() => {
    if (autoSend || stateRef.current.phase !== "listening" || !stateRef.current.candidate) return;
    disarmQuietTimer();
    applyRef.current({ kind: "settle" });
  }, [autoSend]);

  // The turn is over once its rows are in and the agent is idle again. The transcript is a
  // store owned by the daemon, not a local prop event, so an effect is where it is observed.
  /* eslint-disable react-you-might-not-need-an-effect/no-event-handler, react-you-might-not-need-an-effect/no-pass-data-to-parent -- the turn's rows arrive from the daemon's transcript, and the loop owns the send it follows */
  useEffect(() => {
    if (state.phase !== "waiting") return;
    // A dispatched command's turn can start and end before its id arrives, so the busy
    // session is remembered from the moment the wait starts, not from the receipt.
    if (turnActive) busyWhileWaitingRef.current = true;
    if (!sent) return;
    // Resolved by id on every pass: replay can renumber the transcript, so a saved index can
    // bound another turn's rows.
    const turn = promptTurn(activity, sent.promptId, sameTurnIdsRef.current);
    if (!turn) {
      landedRef.current = false;
      return;
    }
    if (!landedRef.current) {
      landedRef.current = true;
      // An error already on the banner is an earlier turn's; only a later one is this turn's.
      errorAtLandingRef.current = sessionError;
      landedLengthRef.current = activity.length;
    }
    if (turnActive) {
      busyAfterLandingRef.current = true;
      // Only a prompt that arrives while this turn runs steered it. One already on screen
      // when the row landed started a turn of its own, whose reply is not ours to read.
      for (const row of activity.slice(Math.max(turn.index + 1, landedLengthRef.current))) {
        if (row.kind === "user_prompt") sameTurnIdsRef.current.add(row.id);
      }
      return;
    }
    // A turn that failed after its prompt landed has no reply to read; listening again as if
    // it succeeded would hide the failure from a hands-free user. A reply of our own outranks a
    // banner, which may belong to a later turn.
    if (turn.reply === null && sessionError !== null && sessionError !== errorAtLandingRef.current) {
      applyRef.current({ kind: "error", message: sessionError });
      return;
    }
    // Queued and not started yet: the turn on screen is the one ahead of this command. A row
    // after the prompt, prose in it, or a busy session mean this command's turn already ran.
    const turnSeen =
      busyAfterLandingRef.current ||
      turn.end < activity.length ||
      turn.reply !== null ||
      // A dispatched command is never queued, so the session was busy for its own turn.
      (!sent.queued && busyWhileWaitingRef.current);
    if (!turnSeen) return;
    // With no reply to read, a banner is the only sign this turn failed. It can repeat the
    // previous turn's text, and a hands-free user hears nothing if the loop stays silent.
    if (turn.reply === null && sessionError !== null) {
      applyRef.current({ kind: "error", message: sessionError });
      return;
    }
    applyRef.current({ kind: "turn-ended", reply: turn.reply });
  }, [state.phase, sent, turnActive, activity, sessionError]);
  /* eslint-enable react-you-might-not-need-an-effect/no-event-handler */

  // The user can remove a confirmed command, or clear the queue, before it drains. Only a
  // confirmed removal is reported: a drain also takes the row away, and its echo follows.
  useEffect(() => {
    if (state.phase !== "waiting") return;
    const stopIfRemoved = () => {
      if (!sent || landedRef.current || !droppedIdsRef.current.has(sent.promptId)) return;
      applyRef.current({ kind: "error", message: COMMAND_REMOVED });
    };
    stopIfRemoved();
    return subscribeQueueDrops(sessionId, (droppedIds) => {
      for (const id of droppedIds) droppedIdsRef.current.add(id);
      stopIfRemoved();
    });
  }, [state.phase, sent, sessionId]);

  const end = () => {
    disarmQuietTimer();
    disarmApprovalTimer();
    approvalSpeechRef.current = false;
    applyRef.current({ kind: "end" });
  };
  const close = () => {
    mountedRef.current = false;
    wantListeningRef.current = false;
    disarmQuietTimer();
    disarmApprovalTimer();
    approvalSpeechRef.current = false;
    recognitionRef.current?.abort();
    stopSpeaking();
    onClose();
  };

  return (
    <div
      data-testid="voice-mode"
      role="region"
      aria-label="Voice mode"
      className="mx-4 mb-2 rounded-xl border border-surface-700 bg-surface-850 p-4"
    >
      <div className="flex items-center gap-2">
        <Mic className={`h-4 w-4 ${state.phase === "listening" ? "text-brand-400" : "text-text-dim"}`} />
        <span className="text-sm font-medium text-text-primary">Voice mode</span>
        <button
          type="button"
          onClick={close}
          aria-label="Close voice mode"
          title="Close voice mode"
          className="ml-auto inline-flex h-8 w-8 items-center justify-center rounded-md text-text-secondary hover:bg-surface-800 hover:text-text-primary"
        >
          <X className="h-4 w-4" />
        </button>
      </div>

      <div className="mt-2 text-xs md:text-meta text-text-secondary" aria-live="polite">
        {state.phase === "ended"
          ? (state.error ?? "Voice mode ended.")
          : state.phase === "confirming"
            ? PHASE_COPY.confirming
            : state.phase === "waiting"
              ? PHASE_COPY.waiting
              : state.phase === "speaking"
                ? PHASE_COPY.speaking
                : autoSend
                  ? PHASE_COPY.listening
                  : PHASE_COPY.listeningManual}
      </div>

      {(state.phase === "listening" || state.phase === "confirming") && (
        <label className="mt-2 flex w-fit items-center gap-2 text-xs md:text-meta text-text-dim">
          <input
            type="checkbox"
            checked={autoSend}
            onChange={toggleAutoSend}
            data-testid="voice-auto-send"
            className="h-3.5 w-3.5 accent-brand-500"
          />
          Send when I pause
        </label>
      )}

      {state.phase === "listening" && state.heard && (
        <div className="mt-1 text-sm text-text-dim" data-testid="voice-heard">
          {state.heard}
        </div>
      )}

      {state.phase === "confirming" && state.candidate && (
        <div
          data-testid="voice-candidate"
          className="mt-2 rounded-md border border-surface-700 bg-surface-900 px-3 py-2 text-sm text-text-primary"
        >
          {state.candidate}
        </div>
      )}

      {state.phase === "speaking" && (
        <div className="mt-2 flex justify-end">
          <button
            type="button"
            onClick={end}
            className="inline-flex h-8 items-center gap-1.5 rounded-md px-2 text-xs text-text-secondary hover:bg-surface-800 hover:text-text-primary"
          >
            <Volume2 className="h-3.5 w-3.5" />
            Stop
          </button>
        </div>
      )}

      <div className="mt-3 flex items-center justify-end gap-2">
        {(state.phase === "listening" || state.phase === "waiting") && (
          <button
            type="button"
            onClick={end}
            className="inline-flex h-9 items-center rounded-md border border-surface-700 px-3 text-xs md:text-meta text-text-secondary hover:bg-surface-800 hover:text-text-primary"
          >
            End
          </button>
        )}
        {state.phase === "confirming" && (
          <>
            <button
              type="button"
              onClick={() => {
                resetTranscript();
                applyRef.current({ kind: "discard" });
              }}
              className="inline-flex h-9 items-center rounded-md border border-surface-700 px-3 text-xs md:text-meta text-text-secondary hover:bg-surface-800 hover:text-text-primary"
            >
              Say again
            </button>
            <button
              type="button"
              onClick={() => applyRef.current({ kind: "confirm" })}
              className="inline-flex h-9 items-center gap-1.5 rounded-md bg-brand-600 px-3 text-xs md:text-meta font-medium text-text-on-brand hover:bg-brand-hover"
            >
              <Check className="h-3.5 w-3.5" />
              Send
            </button>
          </>
        )}
        {state.phase === "ended" && (
          <button
            type="button"
            onClick={close}
            className="inline-flex h-9 items-center rounded-md border border-surface-700 px-3 text-xs md:text-meta text-text-secondary hover:bg-surface-800 hover:text-text-primary"
          >
            Close
          </button>
        )}
      </div>
    </div>
  );
}
