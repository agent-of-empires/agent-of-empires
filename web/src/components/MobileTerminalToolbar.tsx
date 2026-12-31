import { useCallback } from "react";
import type { Ref, RefObject } from "react";
import { useHoldRepeat } from "../hooks/useHoldRepeat";
import { readClipboardText } from "../lib/clipboard";
import { reportInfo } from "../lib/toastBus";
import { invalidateRetainedImeContext } from "../lib/mobileKeyboardProxy";
import { MAX_TOOLBAR_KEYS, toolbarKeySpec, type ToolbarKeyId, type ToolbarKeySpec } from "../lib/terminalToolbarKeys";
import { StrokeIcon } from "./icons";

function execCommandPaste(): boolean {
  try {
    return document.execCommand("paste");
  } catch {
    return false;
  }
}

interface Props {
  /** The configured row, in order. */
  keys: readonly ToolbarKeyId[];
  sendData: (data: string) => boolean;
  sendPaste: (text: string, submit: boolean) => boolean;
  captureWriteAdmission: () => () => boolean;
  /** Opens the compose sheet, also the fallback when the clipboard cannot be read. */
  onCompose: () => void;
  /** This terminal has a Compose draft: the Compose key carries a dot and says so. */
  hasDraft?: boolean;
  /** At a password prompt the Compose key is disabled: the sheet would show and learn the secret. */
  secretPrompt?: boolean;
  keyboardOpen: boolean;
  /** No soft keyboard: sit lower, smaller, inset from the rounded screen corners, and end with Enter if it fits. */
  compact: boolean;
  ctrlActive: boolean;
  onCtrlToggle: () => void;
  onCtrlClear: () => void;
  /** The live view's hidden input element, which owns keyboard focus. */
  inputElRef: RefObject<HTMLTextAreaElement | null>;
  /** Asked inside Enter's tap while the keyboard is closed: whether Enter picks a choice that wants typed text, so
   *  focus moves in the same tap, the only time iOS opens the keyboard. */
  enterOpensKeyboard?: () => boolean;
  /** The row's element, for a parent that measures it. */
  rowRef?: Ref<HTMLDivElement>;
  /** Before the socket opens: the row holds its height, and no key acts. */
  disabled?: boolean;
}

// Uniform floating key pills, matching the header's controls; one height, label size and icon weight keep the row calm.
const KEY_BASE =
  "flex-1 min-w-0 h-10 flex items-center justify-center rounded-full border transition-[color,background-color,scale] duration-75 active:scale-95 select-none touch-manipulation [-webkit-touch-callout:none]";
const KEY_CLASS = `${KEY_BASE} float-control text-text-primary active:bg-surface-700`;
const LATCHED_KEY_CLASS = `${KEY_BASE} border-brand-500/80 bg-brand-600/30 text-brand-400`;
// Compose is the primary action: a neutral cap with an accent glyph, so it never reads as latched.
const COMPOSE_KEY_CLASS = `${KEY_BASE} float-control text-brand-400 active:bg-surface-700`;

const ARROW_ROTATION = { up: 0, right: 90, down: 180, left: 270 } as const;

/** An icon where the mono font's glyph renders small or boxed, otherwise the label. */
function KeyFace({ spec }: { spec: ToolbarKeySpec }) {
  switch (spec.id) {
    case "backspace":
      return (
        <StrokeIcon size={18} strokeWidth="1.75" hidden>
          <path d="M10 5a2 2 0 0 0-1.344.519l-6.328 5.74a1 1 0 0 0 0 1.481l6.328 5.741A2 2 0 0 0 10 19h10a2 2 0 0 0 2-2V7a2 2 0 0 0-2-2z" />
          <path d="m12 9 6 6" />
          <path d="m18 9-6 6" />
        </StrokeIcon>
      );
    case "enter":
      return (
        <StrokeIcon size={18} strokeWidth="1.75" hidden>
          <path d="M20 4v7a4 4 0 0 1-4 4H4" />
          <path d="m9 10-5 5 5 5" />
        </StrokeIcon>
      );
    case "up":
    case "down":
    case "left":
    case "right":
      return (
        <StrokeIcon size={18} strokeWidth="1.75" hidden>
          <g transform={`rotate(${ARROW_ROTATION[spec.id]} 12 12)`}>
            <path d="M12 19V5" />
            <path d="m5 12 7-7 7 7" />
          </g>
        </StrokeIcon>
      );
    default:
      return <span className="font-mono text-[12px] md:text-meta font-medium tracking-tight">{spec.label}</span>;
  }
}

function RepeatKey({
  spec,
  onSend,
  disabled,
}: {
  spec: ToolbarKeySpec;
  onSend: (data: string) => void;
  disabled: boolean;
}) {
  const handlers = useHoldRepeat(() => onSend(spec.data!), disabled);
  return (
    <button type="button" aria-label={spec.name} className={KEY_CLASS} disabled={disabled} {...handlers}>
      <KeyFace spec={spec} />
    </button>
  );
}

/** One row of the user's configured terminal keys above the soft keyboard. */
export function MobileTerminalToolbar({
  keys,
  sendData,
  sendPaste,
  captureWriteAdmission,
  onCompose,
  hasDraft = false,
  secretPrompt = false,
  keyboardOpen,
  compact,
  ctrlActive,
  onCtrlToggle,
  onCtrlClear,
  inputElRef,
  enterOpensKeyboard,
  rowRef,
  disabled = false,
}: Props) {
  const haptic = useCallback(() => {
    navigator.vibrate?.(10);
  }, []);

  const refocusTerminal = useCallback(() => {
    // Only re-focus if the input already had focus (keyboard open);
    // a toolbar tap must not summon the keyboard on its own.
    if (keyboardOpen) inputElRef.current?.focus();
  }, [inputElRef, keyboardOpen]);

  // Toolbar sends bypass hidden-input edits; invalidate the IME shadow before delivery.
  const send = useCallback(
    (data: string) => {
      haptic();
      invalidateRetainedImeContext(inputElRef.current);
      const sent = sendData(data);
      onCtrlClear();
      refocusTerminal();
      return sent;
    },
    [sendData, inputElRef, onCtrlClear, refocusTerminal, haptic],
  );

  const paste = async () => {
    const canWrite = captureWriteAdmission();
    if (!canWrite()) return;
    haptic();
    if (!window.isSecureContext) {
      // No Clipboard API on a plain-HTTP origin.
      const active = document.activeElement;
      const editable = active instanceof HTMLTextAreaElement || active instanceof HTMLInputElement;
      if (keyboardOpen && editable && execCommandPaste()) return;
      onCompose();
      return;
    }
    const text = await readClipboardText();
    if (!canWrite()) {
      reportInfo("Paste cancelled. Try again or use Compose.");
      return;
    }
    if (!text) {
      // The compose sheet's native long-press paste still works.
      onCompose();
      return;
    }
    invalidateRetainedImeContext(inputElRef.current);
    sendPaste(text, false);
  };

  const renderKey = (spec: ToolbarKeySpec) => {
    switch (spec.id) {
      case "ctrl":
        return (
          <button
            key={spec.id}
            type="button"
            aria-label={spec.name}
            aria-pressed={ctrlActive}
            disabled={disabled}
            className={ctrlActive ? LATCHED_KEY_CLASS : KEY_CLASS}
            onClick={() => {
              haptic();
              onCtrlToggle();
            }}
          >
            <KeyFace spec={spec} />
          </button>
        );
      case "paste":
        return (
          <button
            key={spec.id}
            type="button"
            aria-label={spec.name}
            className={KEY_CLASS}
            disabled={disabled}
            onClick={paste}
          >
            <StrokeIcon size={18} strokeWidth="1.75" hidden>
              <rect x="9" y="2" width="6" height="4" rx="1" />
              <path d="M8 4H6a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V6a2 2 0 0 0-2-2h-2" />
            </StrokeIcon>
          </button>
        );
      case "compose":
        return (
          <button
            key={spec.id}
            type="button"
            aria-label={hasDraft ? "Compose, draft saved. Tap to continue" : spec.name}
            disabled={disabled || secretPrompt}
            className={`${COMPOSE_KEY_CLASS} relative disabled:opacity-40`}
            onClick={() => {
              haptic();
              onCompose();
            }}
          >
            <StrokeIcon size={18} strokeWidth="1.75" hidden>
              <path d="M12 3H5a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2v-7" />
              <path d="M18.375 2.625a1 1 0 0 1 3 3l-9.013 9.014a2 2 0 0 1-.853.505l-2.873.84a.5.5 0 0 1-.62-.62l.84-2.873a2 2 0 0 1 .506-.852z" />
            </StrokeIcon>
            {hasDraft && (
              <span
                aria-hidden="true"
                className="absolute top-1.5 right-[calc(50%-14px)] size-[7px] rounded-full bg-text-secondary"
              />
            )}
          </button>
        );
      case "enter":
        return (
          <button
            key={spec.id}
            type="button"
            aria-label={spec.name}
            className={KEY_CLASS}
            disabled={disabled}
            onClick={() => {
              const openKeyboard = !keyboardOpen && (enterOpensKeyboard?.() ?? false);
              // Focus only once the Enter went out: a refused write leaves the keyboard closed.
              if (send(spec.data!) && openKeyboard) inputElRef.current?.focus();
            }}
          >
            <KeyFace spec={spec} />
          </button>
        );
      case "ctrl-c":
        return (
          <button
            key={spec.id}
            type="button"
            aria-label={spec.name}
            className={KEY_CLASS}
            disabled={disabled}
            onClick={() => send(spec.data!)}
          >
            <KeyFace spec={spec} />
          </button>
        );
      default:
        return spec.repeat ? (
          <RepeatKey key={spec.id} spec={spec} onSend={send} disabled={disabled} />
        ) : (
          <button
            key={spec.id}
            type="button"
            aria-label={spec.name}
            className={KEY_CLASS}
            disabled={disabled}
            onClick={() => send(spec.data!)}
          >
            <KeyFace spec={spec} />
          </button>
        );
    }
  };

  if (keys.length === 0) return null;
  // The soft keyboard's return key covers Enter only while it is up; a full row has no room for it.
  const row = compact && keys.length < MAX_TOOLBAR_KEYS && !keys.includes("enter") ? [...keys, "enter" as const] : keys;
  return (
    <div
      // The parent drops its home-indicator padding for this bar (index.css .home-indicator-clearance), so the bar
      // runs to the screen edge and owns the clearance. With the keyboard up iOS may still report the inset, so the
      // keys keep all of it. Without, they drop to 8px less than the inset and move in from the rounded corners.
      ref={rowRef}
      data-terminal-toolbar
      data-compact={compact || undefined}
      className={`shrink-0 sticky bottom-0 flex items-center gap-1.5 pt-1.5 bg-surface-900 ${disabled ? "opacity-60" : ""} ${
        compact
          ? "px-[max(0.5rem,calc(env(safe-area-inset-bottom)*0.7))] pb-[max(0.375rem,calc(env(safe-area-inset-bottom)-0.5rem))] [&_button]:h-9 [&_svg]:size-4 [&_span]:text-[11px]"
          : "px-2 pb-[calc(env(safe-area-inset-bottom)+0.375rem)]"
      }`}
      // Prevent toolbar taps from stealing focus away from the proxy input.
      onMouseDown={(e) => e.preventDefault()}
    >
      {row.map((id) => renderKey(toolbarKeySpec(id)))}
    </div>
  );
}
