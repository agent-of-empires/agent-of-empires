// Approval card. Renders a pending tool-call approval inline in the
// conversation, matching the visual language of ToolCards.tsx so it
// reads as part of the same flow rather than a separate widget.
//
// Destructive vs benign:
//   - Benign: single-tap "Allow" / "Always" / "Deny" trio.
//   - Destructive: "Allow" requires an 800ms hold by pointer, touch, or
//     Space/Enter (haptic on touch); swipe never approves.
//
// A `choice` approval is a third shape: the daemon classified the
// agent's options as a list of answers rather than a permission
// vocabulary (`is_choice_list` in src/acp/approvals.rs), so the card
// renders those labels and posts back the picked option_id. Destructive
// chrome still wins the header, but not the action area: holding cannot
// express which answer was meant.
//
// Submitting disables actions until the hook confirms resolution or rejects
// to permit retry. Confirmed HTTP responses and broadcasts remove the card.

import {
  Fragment,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent,
} from "react";
import { AlertTriangle, Check, ChevronDown, Eye, MessageCircleQuestion, Shield, X } from "lucide-react";
import type { Approval, ApprovalDecision, ApprovalOptionKind } from "../../lib/acpTypes";
import { useServerDown, OFFLINE_TITLE } from "../../lib/connectionState";
import { hasArgsBody, humanizePermissionTitle, parseJsonObject, previewFromArgs } from "../../lib/acpArgs";
import { OptionPreview } from "./OptionPreview";
import { PlanModal } from "./PlanModal";
import { approvalLabel, canAllowAlways, canAllowOnce, canDeclineApproval, isChoiceApproval } from "./approvalLabel";
import { useRequestState, type RequestPhase } from "./requestState";
import {
  PROMPT_CARD,
  PROMPT_CARD_HEADER,
  PROMPT_ERROR,
  PROMPT_KIND,
  PROMPT_KIND_DESTRUCTIVE,
  PROMPT_PRIMARY,
  PROMPT_REFUSE,
  PROMPT_SECONDARY,
} from "./promptCard";

interface Props {
  approval: Approval;
  canDecide: boolean;
  onResolve: (decision: ApprovalDecision, optionId?: string) => Promise<void>;
}

const LONG_PRESS_MS = 800;

export function ApprovalCard({ approval, canDecide, onResolve }: Props) {
  const offline = useServerDown();
  const [phase, setPhase] = useRequestState<RequestPhase>(approval.nonce, "phase", () => "pending");
  const [progress, setProgress] = useState(0);
  const [held, setHeld] = useState<string | null>(null);
  const [planOpen, setPlanOpen] = useState(false);
  const [focusedOption, setFocusedOption] = useState<string | null>(null);
  // Touch cannot hover or focus without submitting, so a Preview toggle pins one.
  const [pinnedOption, setPinnedOption] = useState<string | null>(null);
  const pressTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const progressTimer = useRef<ReturnType<typeof setInterval> | null>(null);
  const holdGeneration = useRef(0);
  const decisionsEnabled = canDecide && !offline && phase !== "submitting";
  const decisionAllowedRef = useRef(decisionsEnabled);
  const [previousDecisionsEnabled, setPreviousDecisionsEnabled] = useState(decisionsEnabled);

  const raw = approval.tool_call.args_preview;
  const options = approval.options ?? [];
  const isChoice = isChoiceApproval(approval);
  const focusedPreview = options.find((o) => o.option_id === (pinnedOption ?? focusedOption))?.preview;
  // Allow, Always and Deny show the preview of the option of their kind on hover or focus,
  // with the backend's fallback order (pick_option_id). No match clears the preview.
  const idOf = (...kinds: ApprovalOptionKind[]) =>
    kinds.map((k) => options.find((o) => o.kind === k)?.option_id).find((v) => v !== undefined);
  const previewOf = (...kinds: ApprovalOptionKind[]) => {
    const id = idOf(...kinds);
    const focus = () => setFocusedOption(id ?? null);
    return { onFocus: focus, onMouseEnter: focus };
  };
  const previewToggle = (id: string | undefined, label: string, inRow = false) =>
    options.find((o) => o.option_id === id)?.preview ? (
      <button
        key={label}
        type="button"
        className={`${PROMPT_SECONDARY} shrink-0 gap-1`}
        aria-expanded={pinnedOption === id}
        aria-label={inRow ? `Preview ${label}` : undefined}
        onClick={() => {
          // Unpinning also drops the stale hover or focus, or the preview would stay.
          if (pinnedOption === id) setFocusedOption(null);
          setPinnedOption(pinnedOption === id ? null : (id ?? null));
        }}
      >
        <Eye className="h-3.5 w-3.5" />
        {inRow ? "Preview" : `Preview ${label}`}
      </button>
    ) : null;
  const allowId = idOf("allow_once", "allow_always");
  const alwaysId = idOf("allow_always", "allow_once");
  // One option behind both Allow and Always needs one toggle.
  const trioToggles = isChoice
    ? []
    : [
        previewToggle(allowId, "Allow"),
        approval.destructive || alwaysId === allowId ? null : previewToggle(alwaysId, "Always"),
        previewToggle(idOf("reject_once", "reject_always"), "Deny"),
      ].filter(Boolean);
  // A destructive tool can still ask its question through an option
  // list, and single-tapping one of those would run it. Every allowing
  // option keeps the hold; a reject-kind option is safe to tap, which
  // matches the trio reserving single-tap for Deny. See #3741.
  const optionNeedsHold = (kind: ApprovalOptionKind) =>
    approval.destructive && (kind === "allow_once" || kind === "allow_always");
  // Benign approvals collapse to a one-line preview so the queue stays
  // scannable; destructive ones default expanded so the full command is
  // in view before a hold-to-allow. Either way the toggle stays under
  // user control and nothing re-expands it on plan approval. See #1767.
  // An answer list defaults expanded too: its args carry the question.
  const [expanded, setExpanded] = useState(approval.destructive || isChoice);
  const preview = useMemo(() => previewFromArgs(raw), [raw]);
  const canExpand = useMemo(() => hasArgsBody(raw), [raw]);
  const showEmptyArgsState = raw.trim() === "";
  const Header = canExpand ? "button" : "div";

  // Reset only the hold presentation; a permission change must not close the plan.
  if (previousDecisionsEnabled !== decisionsEnabled) {
    setPreviousDecisionsEnabled(decisionsEnabled);
    setHeld(null);
    setProgress(0);
  }

  useEffect(() => {
    return () => {
      if (pressTimer.current) clearTimeout(pressTimer.current);
      if (progressTimer.current) clearInterval(progressTimer.current);
    };
  }, []);

  const submit = useCallback(
    async (decision: ApprovalDecision, optionId?: string) => {
      if (!decisionAllowedRef.current) return;
      setPhase("submitting");
      try {
        await onResolve(decision, optionId);
      } catch {
        setPhase("rolled-back");
      }
    },
    [onResolve, setPhase],
  );

  const clearHoldTimers = useCallback(() => {
    if (pressTimer.current) {
      clearTimeout(pressTimer.current);
      pressTimer.current = null;
    }
    if (progressTimer.current) {
      clearInterval(progressTimer.current);
      progressTimer.current = null;
    }
  }, []);

  // One hold owns the timers. Generations retire callbacks queued before
  // another hold, pointer release, or authority change.
  const startLongPress = (key: string, run: () => void) => {
    if (!decisionAllowedRef.current) return;
    clearHoldTimers();
    holdGeneration.current += 1;
    const generation = holdGeneration.current;
    setHeld(key);
    setProgress(0);
    progressTimer.current = setInterval(() => {
      if (holdGeneration.current !== generation || !decisionAllowedRef.current) return;
      setProgress((p) => Math.min(100, p + (100 / LONG_PRESS_MS) * 30));
    }, 30);
    pressTimer.current = setTimeout(() => {
      if (holdGeneration.current !== generation || !decisionAllowedRef.current) return;
      clearHoldTimers();
      if (typeof navigator !== "undefined" && "vibrate" in navigator) {
        try {
          (navigator as Navigator & { vibrate?: (p: number) => void }).vibrate?.(20);
        } catch {
          // ignore
        }
      }
      setHeld(null);
      run();
    }, LONG_PRESS_MS);
  };

  // Releasing retires the generation as well as the timers, so an
  // ambiguous multi-touch resolves nothing rather than the wrong thing.
  const cancelLongPress = useCallback(() => {
    holdGeneration.current += 1;
    clearHoldTimers();
    setHeld(null);
    setProgress(0);
  }, [clearHoldTimers]);

  // Only native decisions need authority. Retire a withdrawn hold before paint,
  // including callbacks already queued when the current receipt changed.
  useLayoutEffect(() => {
    decisionAllowedRef.current = decisionsEnabled;
    if (!decisionsEnabled) {
      holdGeneration.current += 1;
      clearHoldTimers();
    }
    return () => {
      decisionAllowedRef.current = false;
    };
  }, [decisionsEnabled, clearHoldTimers]);

  // A key or button released after the window lost focus never reaches the
  // card, so losing the window or hiding the page ends any hold in progress.
  useEffect(() => {
    if (held === null) return;
    const onVisibility = () => {
      if (document.hidden) cancelLongPress();
    };
    window.addEventListener("blur", cancelLongPress);
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      window.removeEventListener("blur", cancelLongPress);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [held, cancelLongPress]);

  // Space or Enter held on a focused button is the keyboard hold. Key
  // repeat would restart it, so only the first keydown counts; release,
  // button blur and window blur cancel it like lifting a finger.
  const isHoldKey = (e: KeyboardEvent) => e.key === " " || e.key === "Enter";
  const holdKeyDown = (e: KeyboardEvent, key: string, run: () => void) => {
    if (!isHoldKey(e)) return;
    e.preventDefault();
    if (!e.repeat) startLongPress(key, run);
  };
  const holdKeyUp = (e: KeyboardEvent) => {
    if (!isHoldKey(e)) return;
    e.preventDefault();
    cancelLongPress();
  };

  const submitting = phase === "submitting";
  const blocked = !decisionsEnabled;
  // Native authority, offline state, and submission all disable native decisions.
  const blockedClass = submitting ? "cursor-wait opacity-60" : blocked ? "cursor-not-allowed opacity-50" : "";

  return (
    <div
      className={[
        PROMPT_CARD,
        approval.destructive ? "border-status-error/40 bg-status-error/5" : "border-brand-700/40 bg-surface-850",
      ].join(" ")}
      role="alertdialog"
      data-nonce={approval.nonce}
      aria-label={`${isChoice && !approval.destructive ? "Question" : "Approval needed"}: ${humanizePermissionTitle(
        approval.tool_call.name,
      )}`}
    >
      <Header
        type={canExpand ? "button" : undefined}
        onClick={canExpand ? () => setExpanded((v) => !v) : undefined}
        aria-expanded={canExpand ? expanded : undefined}
        className={[PROMPT_CARD_HEADER, canExpand ? "cursor-pointer hover:bg-surface-700/30" : ""].join(" ")}
      >
        {approval.destructive ? (
          <AlertTriangle className="h-3.5 w-3.5 shrink-0 text-status-error-text" />
        ) : isChoice ? (
          <MessageCircleQuestion className="h-3.5 w-3.5 shrink-0 text-brand-500" />
        ) : (
          <Shield className="h-3.5 w-3.5 shrink-0 text-brand-500" />
        )}
        <span className={approval.destructive ? PROMPT_KIND_DESTRUCTIVE : PROMPT_KIND}>{approvalLabel(approval)}</span>
        <span className="shrink-0 font-mono text-xs md:text-meta text-text-secondary">
          {humanizePermissionTitle(approval.tool_call.name)}
        </span>
        {preview && (
          <span className="min-w-0 flex-1 truncate font-mono text-xs md:text-meta text-text-dim">{preview}</span>
        )}
        {canExpand && (
          <ChevronDown
            className={[
              "ml-auto h-3.5 w-3.5 shrink-0 text-text-dim transition-transform",
              expanded ? "rotate-180" : "",
            ].join(" ")}
          />
        )}
      </Header>

      {(expanded || showEmptyArgsState) && <ArgsView raw={raw} />}

      {phase === "rolled-back" && <p className={`${PROMPT_ERROR} pt-2`}>Could not submit. Try again.</p>}
      {offline && <p className={`${PROMPT_ERROR} pt-2`}>{OFFLINE_TITLE}</p>}

      {approval.plan && (
        <div className="px-2 pt-2">
          <button type="button" className={`${PROMPT_SECONDARY} w-full`} onClick={() => setPlanOpen(true)}>
            View plan
          </button>
        </div>
      )}
      {planOpen && approval.plan && (
        <PlanModal
          plan={approval.plan}
          canDecide={canDecide}
          submitting={submitting}
          offline={offline}
          canAllowOnce={canAllowOnce(approval)}
          canAllowAlways={canAllowAlways(approval)}
          canDeny={canDeclineApproval(approval)}
          options={isChoice ? options : undefined}
          onDecide={(decision, optionId) => void submit(decision, optionId)}
          onClose={() => setPlanOpen(false)}
        />
      )}

      {isChoice && (
        <div className="flex flex-col gap-1.5 p-2">
          {approval.destructive && (
            <p className="px-1 pb-0.5 text-[12px] md:text-meta text-status-error-text">Hold an answer to confirm.</p>
          )}
          {options.map((option) => {
            const needsHold = optionNeedsHold(option.kind);
            const pick = () => void submit("Allow", option.option_id);
            return (
              <div key={option.option_id} className="flex items-stretch gap-1.5">
                <button
                  type="button"
                  className={[
                    "relative isolate min-w-0 flex-1 overflow-hidden rounded-lg border cursor-pointer transition-colors",
                    "px-3 py-2 max-md:py-3 text-left md:text-body max-md:text-[15px] font-medium text-text-primary break-words",
                    needsHold
                      ? "border-status-error/40 bg-status-error/10 enabled:hover:border-status-error/70"
                      : "border-surface-600/70 bg-surface-800 enabled:hover:border-brand-600/60 enabled:hover:bg-brand-700/10",
                    blockedClass,
                  ].join(" ")}
                  disabled={blocked}
                  // Mouse-leave and touch-cancel abort the hold, so a slip
                  // never runs a destructive answer.
                  onClick={needsHold ? undefined : pick}
                  onMouseDown={needsHold ? () => startLongPress(option.option_id, pick) : undefined}
                  onMouseUp={needsHold ? cancelLongPress : undefined}
                  onMouseLeave={needsHold ? cancelLongPress : undefined}
                  onTouchStart={needsHold ? () => startLongPress(option.option_id, pick) : undefined}
                  onTouchEnd={needsHold ? cancelLongPress : undefined}
                  onTouchCancel={needsHold ? cancelLongPress : undefined}
                  onKeyDown={needsHold ? (e) => holdKeyDown(e, option.option_id, pick) : undefined}
                  onKeyUp={needsHold ? holdKeyUp : undefined}
                  onFocus={() => setFocusedOption(option.option_id)}
                  onMouseEnter={() => setFocusedOption(option.option_id)}
                  onBlur={needsHold ? cancelLongPress : undefined}
                >
                  <span className="relative z-10">{option.name}</span>
                  {needsHold && (
                    <span
                      className="absolute inset-0 origin-left bg-rose-500/40"
                      style={{ transform: `scaleX(${(held === option.option_id ? progress : 0) / 100})` }}
                      aria-hidden="true"
                    />
                  )}
                </button>
                {previewToggle(option.option_id, option.name, true)}
              </div>
            );
          })}
          {focusedPreview && <OptionPreview text={focusedPreview} />}
        </div>
      )}

      {trioToggles.length > 0 && <div className="flex flex-wrap gap-1.5 px-2 pt-2">{trioToggles}</div>}

      {!isChoice && focusedPreview && (
        <div className="px-2 pt-1">
          <OptionPreview text={focusedPreview} />
        </div>
      )}

      <div className={["flex items-stretch gap-1.5 p-2", isChoice ? "pt-0" : ""].join(" ")}>
        {isChoice ? null : approval.destructive ? (
          <button
            type="button"
            className={[
              "relative isolate flex flex-1 items-center justify-center gap-1.5 overflow-hidden",
              "rounded-md bg-rose-600 text-white text-xs md:text-meta font-medium py-2 px-3 enabled:hover:bg-rose-500",
              blockedClass,
            ].join(" ")}
            disabled={blocked}
            onMouseDown={() => startLongPress("allow", () => void submit("Allow"))}
            onMouseUp={cancelLongPress}
            onMouseLeave={cancelLongPress}
            onTouchStart={() => startLongPress("allow", () => void submit("Allow"))}
            onTouchEnd={cancelLongPress}
            onTouchCancel={cancelLongPress}
            onKeyDown={(e) => holdKeyDown(e, "allow", () => void submit("Allow"))}
            onKeyUp={holdKeyUp}
            onBlur={cancelLongPress}
            {...previewOf("allow_once", "allow_always")}
          >
            <Check className="h-3.5 w-3.5 relative z-10" />
            <span className="relative z-10">{submitting ? "Approving…" : "Hold to allow"}</span>
            <span
              className="absolute inset-0 bg-rose-400 origin-left"
              style={{ transform: `scaleX(${(held === "allow" ? progress : 0) / 100})` }}
              aria-hidden="true"
            />
          </button>
        ) : (
          <>
            <button
              type="button"
              className={`${PROMPT_PRIMARY} flex-1 ${blockedClass}`}
              disabled={blocked}
              onClick={() => void submit("Allow")}
              {...previewOf("allow_once", "allow_always")}
            >
              <Check className="h-3.5 w-3.5" />
              Allow
            </button>
            <button
              type="button"
              className={`${PROMPT_SECONDARY} ${blockedClass}`}
              disabled={blocked}
              onClick={() => void submit("AllowAlways")}
              title={offline ? OFFLINE_TITLE : "Allow this tool for the whole session"}
              {...previewOf("allow_always", "allow_once")}
            >
              Always
            </button>
          </>
        )}

        <button
          type="button"
          className={`${PROMPT_REFUSE} ${blockedClass}`}
          disabled={blocked}
          // Dismiss answers nothing, so it cancels rather than denying:
          // a Deny would be mapped onto the first reject-kind option and
          // sent as the user's answer. See #3741.
          onClick={() => void submit(isChoice ? "Cancelled" : "Deny")}
          {...(isChoice
            ? { onFocus: () => setFocusedOption(null), onMouseEnter: () => setFocusedOption(null) }
            : previewOf("reject_once", "reject_always"))}
        >
          <X className="h-3.5 w-3.5" />
          {isChoice ? "Dismiss" : "Deny"}
        </button>
      </div>
    </div>
  );
}

// Maps a JSON args_preview to a definition list. Falls back to a raw
// <pre> when the payload doesn't parse as a plain object — preserves the
// original behaviour for arrays, primitives, and truncated previews
// (preview_args appends a "[truncated]" suffix that breaks JSON.parse).
function ArgsView({ raw }: { raw: string }) {
  const parsed = useMemo(() => parseJsonObject(raw), [raw]);

  // Gemini's confirm-required tools ship no raw_input, so the backend
  // sends an empty args_preview (rather than the literal "null"). Render
  // a dedicated empty-state instead of an empty <pre>. See #1713.
  if (raw.trim() === "") {
    return (
      <p className="border-b border-surface-800/60 bg-surface-950 px-3 py-2 text-meta italic text-text-secondary">
        No raw args provided by agent.
      </p>
    );
  }

  if (!parsed) {
    return (
      <pre className="border-b border-surface-800/60 bg-surface-950 px-3 py-2 font-mono text-[11px] md:text-meta text-text-muted whitespace-pre-wrap break-all max-h-32 overflow-y-auto">
        {raw}
      </pre>
    );
  }

  const entries = Object.entries(parsed).filter(([k]) => !k.startsWith("_aoe_"));
  if (entries.length === 0) return null;

  return (
    <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1.5 border-b border-surface-800/60 bg-surface-950 px-3 py-2.5 max-h-48 overflow-y-auto text-xs md:text-meta">
      {entries.map(([k, v]) => (
        <Fragment key={k}>
          <dt className="font-mono text-[11px] md:text-meta text-text-secondary self-start pt-0.5">{k}</dt>
          <dd className="font-mono text-text-secondary break-all whitespace-pre-wrap min-w-0">
            <ArgValue value={v} />
          </dd>
        </Fragment>
      ))}
    </dl>
  );
}

function ArgValue({ value }: { value: unknown }) {
  if (value === null) return <span className="text-text-dim italic">null</span>;
  if (value === undefined) return <span className="text-text-dim italic">—</span>;
  if (typeof value === "string") {
    return <>{value}</>;
  }
  if (typeof value === "number" || typeof value === "boolean") {
    return <span className="text-amber-300 light-theme:text-status-warning-text">{String(value)}</span>;
  }
  return (
    <pre className="font-mono text-[11px] md:text-meta text-text-muted whitespace-pre-wrap break-all m-0">
      {JSON.stringify(value, null, 2)}
    </pre>
  );
}
