import { Fragment, useEffect, useLayoutEffect, useRef, useState } from "react";
import { AlertTriangle, Check, Clock, Info, Paperclip, RotateCcw, SendHorizontal, X } from "lucide-react";

import { useIsCoarsePointer } from "../../hooks/useIsCoarsePointer";
import {
  QUEUED_ATTACHMENTS_EXPIRED,
  type QueuedPrompt,
  type RejectedPrompt,
  type SessionNotice,
} from "../../lib/acpTypes";
import { useAcpPrefs } from "../../lib/acpPrefs";
import { isClearAlias } from "../../lib/agentProfile";
import { isQueuedPromptLong, queuedStripLayout } from "./queuedPromptsLayout";
import type { QueuedAction, QueuedReason } from "./queuedReason";
import { TRANSCRIPT_COLUMN } from "./transcriptColumn";
import { useIsMobileInput } from "./useComposerHooks";
import { Tooltip } from "../Tooltip";
import { isImeComposing } from "../../lib/ime";

// The amber tones only read on dark themes; light ones take the theme's warning colors.
const AMBER_STRIP =
  "border-amber-900/40 bg-amber-950/20 light-theme:border-status-warning/30 light-theme:bg-status-warning/10 light-theme:**:text-status-warning-text";
const AMBER_ROW =
  "flex items-start gap-2 rounded-lg border border-amber-700/30 bg-amber-950/15 px-2.5 py-1.5 light-theme:border-status-warning/30 light-theme:bg-transparent";
const AMBER_BUTTON_LIGHT =
  "light-theme:border-status-warning/40 light-theme:bg-surface-900 light-theme:hover:bg-surface-850";
const AMBER_DISMISS = `inline-flex shrink-0 items-center justify-center rounded-md border border-amber-700/40 bg-amber-900/20 p-1 text-amber-200 hover:bg-amber-900/60 ${AMBER_BUTTON_LIGHT}`;

/** Full-width strip above the composer, content aligned with the transcript column. */
function Strip({
  tone,
  testId,
  children,
  ...handlers
}: {
  tone: string;
  testId?: string;
  children: React.ReactNode;
  ref?: React.Ref<HTMLDivElement>;
  onFocus?: React.FocusEventHandler;
  onBlur?: React.FocusEventHandler;
  onKeyDown?: React.KeyboardEventHandler;
}) {
  return (
    <div data-testid={testId} className={`border-t ${tone} px-4 py-2`} {...handlers}>
      <div className={TRANSCRIPT_COLUMN}>{children}</div>
    </div>
  );
}

/** Prompts that did not run: the daemon refused them mid-turn, or the agent answered with an error. */
export function RejectedPromptsStrip({
  rejected,
  onRetry,
  onDismiss,
  disabled,
}: {
  rejected: RejectedPrompt[];
  onRetry: (prompt: RejectedPrompt) => Promise<void> | void;
  onDismiss: (id: string) => void;
  /** Retry is gated while the worker restarts: sending would clear the restart
   *  state before the respawn has actually reconnected. */
  disabled: boolean;
}) {
  // Retry reloads attachments first, so a second click would send it twice.
  const [retrying, setRetrying] = useState<ReadonlySet<string>>(() => new Set());
  if (rejected.length === 0) return null;
  const retry = async (prompt: RejectedPrompt) => {
    setRetrying((ids) => new Set(ids).add(prompt.id));
    try {
      await onRetry(prompt);
    } finally {
      setRetrying((ids) => {
        const next = new Set(ids);
        next.delete(prompt.id);
        return next;
      });
    }
  };
  return (
    <Strip tone={AMBER_STRIP}>
      <div className="pb-1.5 text-[11px] md:text-meta uppercase tracking-wider text-amber-300">
        <span className="inline-flex items-center gap-1">
          <AlertTriangle className="h-3 w-3" />
          Rejected ({rejected.length})
        </span>
      </div>
      <ul className="flex flex-col gap-1.5">
        {rejected.map((r) => (
          <li key={r.id} className={`group ${AMBER_ROW}`}>
            <span className="mt-0.5 inline-flex h-4 w-4 shrink-0 items-center justify-center rounded-full bg-amber-500/20 light-theme:bg-status-warning/10 text-[10px] md:text-meta font-semibold text-amber-300">
              !
            </span>
            <div className="min-w-0 flex-1">
              {/* Bounded so a huge paste cannot push the composer off-screen. */}
              <p className="max-h-48 overflow-y-auto whitespace-pre-wrap break-words text-xs md:text-meta text-amber-100">
                {r.text}
              </p>
              {r.attachments?.length ? (
                <p className="mt-0.5 truncate text-[10px] md:text-meta text-amber-300/90">
                  {r.attachments.map((a) => a.name ?? a.kind).join(", ")}
                </p>
              ) : null}
              <p className="mt-0.5 text-[10px] md:text-meta text-amber-400/80">
                {r.reason === "prompt_failed"
                  ? "The agent rejected the prompt."
                  : r.reason === "mode_not_applied"
                    ? "The agent did not accept the session's mode; prompt was not sent."
                    : r.reason === QUEUED_ATTACHMENTS_EXPIRED
                      ? "Attachments expired. Attach the files again to resend this prompt."
                      : "Agent was busy; prompt was not sent."}
              </p>
            </div>
            {r.reason !== QUEUED_ATTACHMENTS_EXPIRED ? (
              <button
                type="button"
                onClick={() => void retry(r)}
                disabled={disabled || retrying.has(r.id)}
                className={`inline-flex shrink-0 items-center gap-1 rounded-md border border-amber-700/60 bg-amber-900/30 px-2 py-1 text-[10px] md:text-meta font-mono uppercase tracking-wide text-amber-100 hover:bg-amber-900/60 disabled:cursor-not-allowed disabled:opacity-40 disabled:hover:bg-amber-900/30 ${AMBER_BUTTON_LIGHT} light-theme:disabled:hover:bg-surface-900`}
                aria-label="Retry rejected prompt"
              >
                <RotateCcw className="h-3 w-3" />
                Retry
              </button>
            ) : null}
            <button
              type="button"
              onClick={() => onDismiss(r.id)}
              className={AMBER_DISMISS}
              aria-label="Dismiss rejected prompt"
            >
              <X className="h-3 w-3" />
            </button>
          </li>
        ))}
      </ul>
    </Strip>
  );
}

interface NoticeTone {
  strip: string;
  row: string;
  icon: string;
  dismiss: string;
}

// Solid theme surfaces: a translucent severity wash darkens a light theme's
// surface below AA for the text on it, so severity rides on border and icon.
// Browsers treat a setTimeout delay above 2^31 - 1 ms as 0, so a config
// written before the server-side cap could otherwise dismiss notices at once.
const MAX_TIMER_DELAY_MS = 2_147_483_647;

const NOTICE_ROW = "flex items-start gap-2 rounded-lg border bg-surface-850 px-2.5 py-1.5";
const NOTICE_DISMISS =
  "inline-flex shrink-0 items-center justify-center rounded-md border border-surface-700 p-1 text-text-primary hover:bg-surface-800";

const ERROR_TONE: NoticeTone = {
  strip: "border-red-700/40 bg-surface-900",
  row: `${NOTICE_ROW} border-red-700/40`,
  icon: "mt-0.5 h-4 w-4 shrink-0 text-status-error",
  dismiss: NOTICE_DISMISS,
};

const WARNING_TONE: NoticeTone = {
  strip: "border-amber-700/40 bg-surface-900",
  row: `${NOTICE_ROW} border-amber-700/40`,
  icon: "mt-0.5 h-4 w-4 shrink-0 text-status-warning",
  dismiss: NOTICE_DISMISS,
};

const INFO_TONE: NoticeTone = {
  strip: "border-sky-700/40 bg-surface-900",
  row: `${NOTICE_ROW} border-sky-700/40`,
  icon: "mt-0.5 h-4 w-4 shrink-0 text-accent-500",
  dismiss: NOTICE_DISMISS,
};

/** An unknown future ACP level reads as advisory rather than alarming. */
function noticeTone(severity: string): NoticeTone {
  if (severity === "error") return ERROR_TONE;
  if (severity === "warning") return WARNING_TONE;
  return INFO_TONE;
}

/** Live advisories the agent pushed outside the turn flow (an approaching rate
 *  limit, a model fallback). Dismissal is local to this tab. */
export function SessionNoticesStrip({
  notices: allNotices,
  onDismiss,
}: {
  notices: SessionNotice[];
  onDismiss: (id: string) => void;
}) {
  const { noticeDisplay, noticeTimeoutSecs } = useAcpPrefs();
  const notices = noticeDisplay === "hidden" ? allNotices.filter((n) => n.severity === "error") : allNotices;

  // One timer per advisory, started when it first appears and kept across renders so a
  // later notice cannot postpone an earlier one. Errors are never auto-dismissed.
  const timers = useRef(new Map<string, ReturnType<typeof setTimeout>>());
  const onDismissRef = useRef(onDismiss);
  useEffect(() => {
    onDismissRef.current = onDismiss;
  }, [onDismiss]);
  useEffect(() => {
    const live = new Set(
      noticeDisplay === "timeout" ? notices.filter((n) => n.severity !== "error").map((n) => n.id) : [],
    );
    for (const [id, timer] of timers.current) {
      if (!live.has(id)) {
        clearTimeout(timer);
        timers.current.delete(id);
      }
    }
    for (const id of live) {
      if (!timers.current.has(id)) {
        timers.current.set(
          id,
          setTimeout(() => onDismissRef.current(id), Math.min(noticeTimeoutSecs * 1000, MAX_TIMER_DELAY_MS)),
        );
      }
    }
  }, [notices, noticeDisplay, noticeTimeoutSecs]);
  useEffect(() => {
    const pending = timers.current;
    return () => {
      for (const timer of pending.values()) clearTimeout(timer);
      pending.clear();
    };
  }, []);

  if (notices.length === 0) return null;
  const strongest = notices.some((n) => n.severity === "error")
    ? "error"
    : notices.some((n) => n.severity === "warning")
      ? "warning"
      : "info";
  return (
    <Strip tone={noticeTone(strongest).strip}>
      <ul className="space-y-1">
        {notices.map((notice) => {
          const tone = noticeTone(notice.severity);
          const Icon = notice.severity === "error" ? AlertTriangle : Info;
          return (
            <li key={notice.id} className={tone.row}>
              <Icon className={tone.icon} />
              <div className="min-w-0 flex-1">
                <p className="text-xs md:text-meta leading-5 text-text-primary">{notice.title}</p>
                {notice.description ? (
                  <p className="mt-0.5 text-[11px] md:text-meta leading-4 text-text-primary">{notice.description}</p>
                ) : null}
              </div>
              <button
                type="button"
                onClick={() => onDismiss(notice.id)}
                className={tone.dismiss}
                aria-label={`Dismiss notice: ${notice.title}`}
              >
                <X className="h-3 w-3" />
              </button>
            </li>
          );
        })}
      </ul>
    </Strip>
  );
}

/** Shown when the adapter rejected `session/set_mode`, typically bypassPermissions
 *  on a claude-agent-acp build without ALLOW_BYPASS. */
export function ModeSwitchFailedNotice({
  failure,
  onDismiss,
}: {
  failure: { modeId: string; reason: string; at: string } | null;
  onDismiss: () => void;
}) {
  if (!failure) return null;
  const friendly =
    failure.modeId === "bypassPermissions"
      ? "YOLO mode (bypassPermissions) is not available on this adapter; the session is running in default permission mode. claude-agent-acp gates bypass on the ALLOW_BYPASS env var. Pick a different mode from the composer or restart the daemon with ALLOW_BYPASS=1."
      : `Could not switch to mode "${failure.modeId}"; the session is staying on its previous mode. Pick a different mode from the composer.`;
  return (
    <Strip tone={AMBER_STRIP}>
      <div className={AMBER_ROW}>
        <Info className="mt-0.5 h-4 w-4 shrink-0 text-amber-300" />
        <div className="min-w-0 flex-1">
          <p className="text-xs md:text-meta leading-5 text-amber-100">{friendly}</p>
          <p className="mt-0.5 font-mono text-[10px] md:text-meta text-amber-400/70">{failure.reason}</p>
        </div>
        <button type="button" onClick={onDismiss} className={AMBER_DISMISS} aria-label="Dismiss mode-switch notice">
          <X className="h-3 w-3" />
        </button>
      </div>
    </Strip>
  );
}

function stripTooltip(queued: QueuedPrompt[], agent: string): string {
  if (queued.some((q) => q.clearPending))
    return "This browser won't resend paused messages. You can remove them individually.";
  if (queued.some((q) => q.waiting))
    return "A message isn't sent yet. This browser sends it after your earlier message.";
  if (queued.some((q) => q.pending))
    return "A message isn't sent yet. This browser sends it when you're back online or reopen this chat.";
  return `Sends when ${agent} is free, even if you close this tab.`;
}

function rowAction(
  prompt: QueuedPrompt,
  reason: QueuedReason,
  blocked: boolean,
  soloAliases: readonly string[],
): QueuedAction {
  if (prompt.waiting) return "dropOnly";
  if (blocked) return "disabled";
  return isClearAlias(prompt.text, soloAliases) ? reason.soloAction : reason.action;
}

// Match MAX_CLEAR_IDS in src/server/api/queue.rs before cancelling local sends.
const MAX_CLEAR_IDS = 200;

interface QueuedPromptsStripProps {
  queued: QueuedPrompt[];
  onRemove: (id: string) => void;
  onEdit: (id: string, text: string) => Promise<boolean>;
  onClear: (ids: string[]) => void;
  clearing?: boolean;
  /** Rows whose removal is unanswered: shown, not editable. */
  unresolvedRemovals?: readonly string[];
  /** Send now when the agent is free, or interrupt a running non-steerable turn. */
  onSendNow: (prompt: QueuedPrompt) => void;
  canSendNow: boolean;
  /** Why the queue is waiting, and what a row's action does about it. */
  reason: QueuedReason;
  /** Start the Session, after which the Daemon sends the queue. */
  onStartAndSend?: () => void;
  /** Stop the running turn, after which the Daemon drains the queue in order. */
  onStopTurn?: () => void;
  /** Commands that run as their own turn: clear and compact aliases. */
  soloAliases?: readonly string[];
  /** The Session's Agent, by display name, for the header's tooltip. */
  agent: string;
  /** Why no row may be sent now; each row's action is disabled with it as the reason. */
  blockedReason?: string | null;
  /** Where focus goes when the last row leaves while the strip holds it. */
  onEmptiedWithFocus?: () => void;
}

const REMOVE = '[data-queue-focus="remove"]';
const REMOVAL_UNRESOLVED = "Waiting to hear whether this message was removed";

/** A × control's row among the strip's, or 0 for Clear and the header. */
const rowOf = (strip: Element, el: Element) =>
  el.matches(REMOVE) ? [...strip.querySelectorAll(REMOVE)].indexOf(el) : 0;

export function QueuedPromptsStrip({
  queued,
  onRemove,
  onEdit,
  onClear,
  clearing = false,
  unresolvedRemovals,
  onSendNow,
  canSendNow,
  reason,
  onStartAndSend,
  onStopTurn,
  soloAliases = NO_ALIASES,
  agent,
  blockedReason,
  onEmptiedWithFocus,
}: QueuedPromptsStripProps) {
  const isMobile = useIsCoarsePointer();
  const touchOnly = useIsMobileInput();
  const [expanded, setExpanded] = useState(false);
  const strip = useRef<HTMLDivElement>(null);
  // The ×, Clear or header holding focus, and its row. Removing a focused node drops focus to the body.
  const holder = useRef<{ el: Element; row: number } | null>(null);
  useLayoutEffect(() => {
    const held = holder.current;
    if (!held) return;
    // Rows above it can leave while it stays, so its place is read again on every render.
    if (held.el.isConnected) {
      if (strip.current) held.row = rowOf(strip.current, held.el);
      return;
    }
    holder.current = null;
    if (document.activeElement && document.activeElement !== document.body) return;
    if (!strip.current) return onEmptiedWithFocus?.();
    // The × now in the removed row's place, else the header while a Clear has every × disabled.
    const removes = strip.current.querySelectorAll<HTMLElement>(`${REMOVE}:not(:disabled)`);
    const next =
      removes[Math.min(held.row, removes.length - 1)] ??
      strip.current.querySelector<HTMLElement>('[data-queue-focus="header"]');
    next?.focus();
  });
  if (queued.length === 0) return null;
  const heldReason = queued.some((q) => q.held)
    ? "Delivery unconfirmed. Remove all held prompts to continue."
    : undefined;
  const sendBlocked = heldReason ?? blockedReason;
  const layout = queuedStripLayout({ queuedCount: queued.length, isMobile, expanded });
  const visible = queued.slice(0, layout.visibleCount);
  const clearRows = visible.slice(0, MAX_CLEAR_IDS);
  const clearLabel = layout.collapsed
    ? `Clear ${clearRows.length} shown`
    : clearRows.length < visible.length
      ? `Clear first ${clearRows.length}`
      : "Clear all";
  const paused = queued.filter((q) => q.clearPending).length;
  const queueReason = heldReason ?? (paused ? `${paused} paused after Clear` : reason.reason);
  return (
    <Strip
      tone="border-surface-800 bg-surface-900/60"
      testId="queued-strip"
      ref={strip}
      onFocus={(e) => {
        const el = e.target.closest("[data-queue-focus]");
        holder.current = el && { el, row: rowOf(e.currentTarget, el) };
      }}
      onBlur={(e) => {
        if (e.relatedTarget) holder.current = null;
        // A blur to nothing while the control stays is the user leaving; one that removed it isn't.
        else {
          const el = e.target;
          queueMicrotask(() => {
            if (el.isConnected && holder.current?.el === el) holder.current = null;
          });
        }
      }}
      // A held Enter would go on to remove each row that focus moves to.
      onKeyDown={(e) => {
        if (e.repeat && e.key === "Enter" && (e.target as Element).closest("[data-queue-focus]")) e.preventDefault();
      }}
    >
      <div className="flex flex-wrap items-center justify-between gap-x-2 gap-y-0.5 pb-1.5 text-meta text-text-secondary">
        {/* The Daemon holds the queue, except rows it hasn't confirmed yet: those live only here. */}
        <Tooltip multiline text={heldReason ?? stripTooltip(queued, agent)}>
          <span
            tabIndex={0}
            data-testid="queued-strip-header"
            data-queue-focus="header"
            className="flex min-w-0 flex-wrap items-baseline gap-x-1 rounded focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500"
          >
            <span className="flex shrink-0 items-center gap-1 uppercase tracking-wider">
              <Clock className="h-3 w-3 shrink-0" />
              {`${paused ? "Queue" : reason.label} (${queued.length})`}
            </span>
            {/* Sentence case after the label; at a narrow width it wraps under it rather than truncating. */}
            {queueReason && (
              <span data-testid="queued-strip-reason" className="min-w-0 wrap-anywhere">
                · {queueReason}
              </span>
            )}
          </span>
        </Tooltip>
        {!clearing && queued.length > 1 && (
          <button
            type="button"
            onClick={() => onClear(clearRows.map((q) => q.id))}
            data-queue-focus="clear"
            className="shrink-0 uppercase tracking-wider text-text-subtle hover:text-text-secondary transition-colors"
          >
            {clearLabel}
          </button>
        )}
      </div>
      <ul className="flex flex-col gap-1.5">
        {visible.map((q, i) => {
          // A clear or compact command on either side means the drain posts these separately.
          const prev = i > 0 ? visible[i - 1] : undefined;
          const showDivider =
            soloAliases.length > 0 &&
            prev !== undefined &&
            (isClearAlias(prev.text, soloAliases) || isClearAlias(q.text, soloAliases));
          return (
            <Fragment key={q.id}>
              {showDivider && (
                <li
                  aria-hidden="true"
                  data-testid="queued-solo-boundary"
                  className="flex items-center gap-2 px-1 text-[10px] md:text-meta uppercase tracking-wider text-amber-300/60 light-theme:text-status-warning-text"
                >
                  <span className="h-px flex-1 bg-amber-500/20 light-theme:bg-status-warning/30" />
                  fires separately
                  <span className="h-px flex-1 bg-amber-500/20 light-theme:bg-status-warning/30" />
                </li>
              )}
              <QueuedPromptRow
                prompt={q}
                clearing={clearing}
                removing={unresolvedRemovals?.includes(q.id) ?? false}
                onRemove={() => onRemove(q.id)}
                onEdit={(text) => onEdit(q.id, text)}
                onSendNow={() => onSendNow(q)}
                onStartAndSend={onStartAndSend}
                onStopTurn={onStopTurn}
                canSendNow={canSendNow}
                action={rowAction(q, reason, !!sendBlocked, soloAliases)}
                disabledReason={
                  sendBlocked ??
                  reason.disabledReason ??
                  // Only a "sends …" reason reads as a sentence after "this message".
                  (reason.reason?.startsWith("sends ") ? `Waiting: this message ${reason.reason}` : undefined)
                }
              />
            </Fragment>
          );
        })}
      </ul>
      {/* Touch shows no tooltip, so the strip says how to edit; a touch-only device has no ↑ or Esc. */}
      {!clearing && visible.some((q) => !q.held) && (
        <p data-testid="queued-strip-edit-hint" className="mt-1.5 text-meta text-text-secondary">
          {touchOnly ? TOUCH_EDIT_HINT : DESKTOP_EDIT_HINT}
        </p>
      )}
      {layout.toggleLabel && (
        <button
          type="button"
          onClick={() => setExpanded((v) => !v)}
          className="mt-1.5 w-full rounded-md border border-dashed border-surface-600 px-2 py-1 text-[11px] md:text-meta font-medium uppercase tracking-wider text-text-subtle hover:bg-surface-800/60 hover:text-text-primary"
        >
          {layout.toggleLabel}
        </button>
      )}
    </Strip>
  );
}

const NO_ALIASES: readonly string[] = [];

/** Every queued-row control is at least 32px square, the banner's size, around an unchanged icon or label. */
const DESKTOP_EDIT_HINT =
  "Click a queued prompt to edit it, or press ↑ in an empty composer. Enter saves, Esc cancels.";
const TOUCH_EDIT_HINT = "Tap a queued prompt to edit it, then tap ✓ to save or Cancel to keep it as it was.";

const ROW_CONTROL = "inline-flex min-h-8 min-w-8 shrink-0 items-center justify-center rounded";

const ACTION_TEXT: Partial<Record<QueuedAction, string>> = {
  stopAndSend: "Stop and send",
  stopAndRun: "Stop and run",
  startAndSend: "Start and send",
};

function QueuedPromptRow({
  prompt,
  clearing,
  removing,
  onRemove,
  onEdit,
  onSendNow,
  onStartAndSend,
  onStopTurn,
  canSendNow,
  action,
  disabledReason,
}: {
  prompt: QueuedPrompt;
  clearing: boolean;
  removing: boolean;
  onRemove: () => void;
  onEdit: (text: string) => Promise<boolean>;
  onSendNow: () => void;
  onStartAndSend?: () => void;
  onStopTurn?: () => void;
  canSendNow: boolean;
  action: QueuedAction;
  disabledReason?: string;
}) {
  const [editing, setEditing] = useState(false);
  const [rowExpanded, setRowExpanded] = useState(false);
  const isLong = isQueuedPromptLong(prompt.text);

  return (
    <li className="group flex items-start gap-2 rounded-lg border border-dashed border-surface-600 bg-transparent px-2.5 py-1.5">
      <span className="mt-0.5 inline-flex h-4 w-4 shrink-0 items-center justify-center rounded-full bg-surface-700 text-[10px] md:text-meta font-semibold text-text-secondary">
        ⏱
      </span>
      {editing ? (
        <QueuedPromptEditor
          key={prompt.id}
          initial={prompt.text}
          held={Boolean(prompt.held)}
          onCancel={() => setEditing(false)}
          onSave={async (text) => {
            const trimmed = text.trim();
            return trimmed && trimmed !== prompt.text ? onEdit(trimmed) : true;
          }}
        />
      ) : (
        <div className="min-w-0 flex-1">
          {/* Expanded text scrolls in a capped box; the toggle stays outside it so it remains reachable. */}
          <div className={isLong && rowExpanded ? "max-h-48 overflow-y-auto" : ""}>
            <button
              type="button"
              disabled={clearing || prompt.held || removing}
              onClick={() => setEditing(true)}
              title={clearing || prompt.held || removing ? undefined : "Click to edit"}
              className={[
                "w-full text-left text-xs md:text-meta leading-5 text-text-secondary whitespace-pre-wrap break-words hover:text-text-primary",
                // `block` overrides line-clamp's -webkit-box display, so the two must stay exclusive.
                isLong && !rowExpanded ? "line-clamp-3" : "block",
              ].join(" ")}
            >
              {prompt.text}
            </button>
          </div>
          {prompt.held && <p className="mt-0.5 text-[11px] text-status-warning-text">Delivery unconfirmed</p>}
          {isLong && (
            <button
              type="button"
              onClick={(e) => {
                e.stopPropagation();
                setRowExpanded((v) => !v);
              }}
              className={`${ROW_CONTROL} text-[11px] md:text-meta font-medium text-text-secondary hover:text-text-primary`}
              aria-label={rowExpanded ? "Collapse queued message" : "Show full queued message"}
            >
              {rowExpanded ? "Show less" : "…"}
            </button>
          )}
          {prompt.clearPending && (
            <p className="text-meta text-text-secondary">Paused. Use × to remove this message.</p>
          )}
          {prompt.attachments && prompt.attachments.length > 0 && (
            <div className="mt-1 flex flex-wrap gap-1.5" data-testid="queued-attachments">
              {prompt.attachments.map((att, i) => (
                <span
                  key={`${att.name ?? att.kind}-${i}`}
                  className="flex items-center gap-1 rounded border border-surface-600 py-0.5 pl-0.5 pr-1.5 text-[10px] md:text-meta text-text-secondary"
                  title={att.name ?? att.kind}
                >
                  {att.kind === "image" && att.dataB64 ? (
                    <img
                      src={`data:${att.mimeType};base64,${att.dataB64}`}
                      alt={att.name ?? "attachment"}
                      className="h-5 w-5 rounded object-cover"
                    />
                  ) : (
                    // Server-hydrated rows carry metadata only, no bytes.
                    <Paperclip className="h-3 w-3" />
                  )}
                  <span className="max-w-[100px] truncate">{att.name ?? att.kind}</span>
                </span>
              ))}
            </div>
          )}
        </div>
      )}
      {!editing && !clearing && !prompt.clearPending && action !== "dropOnly" && (
        <QueuedRowAction
          // The row may already be gone from the Daemon, so it offers nothing to send or stop for.
          action={removing ? "disabled" : action}
          disabledReason={removing ? REMOVAL_UNRESOLVED : disabledReason}
          canSendNow={canSendNow}
          onSendNow={onSendNow}
          onStartAndSend={onStartAndSend}
          onStopTurn={onStopTurn}
        />
      )}
      <button
        type="button"
        disabled={clearing}
        onClick={onRemove}
        title="Drop this queued message"
        data-queue-focus="remove"
        className={`${ROW_CONTROL} text-text-subtle hover:bg-surface-800 hover:text-text-secondary`}
      >
        <X className="h-3.5 w-3.5" />
      </button>
    </li>
  );
}

function QueuedRowAction({
  action,
  disabledReason,
  canSendNow,
  onSendNow,
  onStartAndSend,
  onStopTurn,
}: {
  action: QueuedAction;
  disabledReason?: string;
  canSendNow: boolean;
  onSendNow: () => void;
  onStartAndSend?: () => void;
  onStopTurn?: () => void;
}) {
  const text = ACTION_TEXT[action];
  const handler = action === "startAndSend" ? onStartAndSend : action === "stopAndRun" ? onStopTurn : onSendNow;
  // Starting a Session doesn't need a live Worker; every other action does.
  const available = action !== "disabled" && !!handler && (action === "startAndSend" || canSendNow);
  if (!available) {
    // `aria-disabled`, not `disabled`: a disabled button gets no hover or focus, so its reason
    // couldn't show.
    const why = disabledReason ?? "Send now needs this dashboard connected and the Agent running";
    return (
      <Tooltip text={why} multiline>
        <button
          type="button"
          aria-disabled="true"
          aria-label={why}
          data-testid="queued-send-now"
          className={`${ROW_CONTROL} cursor-not-allowed text-text-subtle opacity-60 ${text ? "px-1.5 text-[11px] md:text-meta font-medium" : ""}`}
        >
          {text ?? <SendHorizontal className="h-3.5 w-3.5" />}
        </button>
      </Tooltip>
    );
  }
  if (text) {
    return (
      <button
        type="button"
        onClick={handler}
        data-testid="queued-send-now"
        className={`${ROW_CONTROL} px-1.5 text-[11px] md:text-meta font-medium text-text-primary hover:bg-surface-800`}
      >
        {text}
      </button>
    );
  }
  return (
    <button
      type="button"
      onClick={handler}
      title="Send this message now"
      aria-label="Send this queued message now"
      data-testid="queued-send-now"
      className={`${ROW_CONTROL} text-text-secondary hover:bg-surface-800 hover:text-text-primary`}
    >
      <SendHorizontal className="h-3.5 w-3.5" />
    </button>
  );
}

function QueuedPromptEditor({
  initial,
  held,
  onCancel,
  onSave,
}: {
  initial: string;
  held: boolean;
  onCancel: () => void;
  onSave: (text: string) => Promise<boolean>;
}) {
  const [draft, setDraft] = useState(initial);
  const textarea = useRef<HTMLTextAreaElement>(null);
  const saving = useRef(false);
  const save = () => {
    if (held || saving.current) return;
    saving.current = true;
    void onSave(draft).then((saved) => {
      saving.current = false;
      if (saved && textarea.current?.value === draft) onCancel();
    });
  };
  return (
    // Leaving the editor saves; moving between its own controls does not.
    <div
      className="contents"
      onBlur={(e) => {
        if (!e.currentTarget.contains(e.relatedTarget)) save();
      }}
      onKeyDown={(e) => {
        if (e.key !== "Escape") return;
        e.preventDefault();
        onCancel();
      }}
    >
      <textarea
        ref={textarea}
        autoFocus
        value={draft}
        readOnly={held}
        onChange={(e) => setDraft(e.target.value)}
        onKeyDown={(e) => {
          if (e.key === "Enter" && !isImeComposing(e) && !e.shiftKey) {
            e.preventDefault();
            save();
          }
        }}
        rows={Math.min(6, Math.max(1, draft.split("\n").length))}
        className="min-w-0 flex-1 resize-none bg-transparent text-xs md:text-meta leading-5 text-text-primary outline-none placeholder:text-text-dim"
      />
      <button
        type="button"
        // Keeps the focus: Safari gives a tapped button none, which would read as leaving.
        onMouseDown={(e) => e.preventDefault()}
        onClick={onCancel}
        title="Cancel (Esc)"
        className={`${ROW_CONTROL} px-1.5 text-[11px] md:text-meta font-medium text-text-secondary hover:bg-surface-800 hover:text-text-primary`}
      >
        Cancel
      </button>
      <button
        type="button"
        disabled={held}
        onMouseDown={(e) => e.preventDefault()}
        onClick={save}
        aria-label="Save"
        title={held ? "Delivery unconfirmed" : "Save (Enter)"}
        className={`${ROW_CONTROL} text-text-dim hover:bg-surface-800 hover:text-emerald-300 light-ground:hover:text-emerald-800`}
      >
        <Check className="h-3.5 w-3.5" />
      </button>
    </div>
  );
}
