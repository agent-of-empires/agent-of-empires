import type { MouseEvent, ReactNode } from "react";
import { StrokeIcon } from "./icons";

interface Props {
  /** The Session's title, as its header shows it. */
  title: string;
  /** The Agent is waiting for a reply: the button reads "Reply in terminal". */
  waiting: boolean;
  keyboardOpen: boolean;
  /** Not connected yet: the row holds its place but a tap does nothing, so nothing is typed into a closed socket. */
  disabled: boolean;
  /** At a password prompt: Compose's autocorrecting sheet would show and learn the secret, so it isn't offered. */
  secretPrompt: boolean;
  /** Must focus synchronously: iOS shows the keyboard only for focus moved inside the tap. */
  onOpen: () => void;
  onClose: () => void;
  /** Opens the compose sheet; omitted while a shown key row has a Compose key. */
  onCompose?: () => void;
  /** This terminal has a Compose draft: the button reads "Draft" with a dot. */
  hasDraft?: boolean;
  /** The arrow joystick, last in the row; it sizes itself. */
  joystick?: ReactNode;
  /** No key row below: the row keeps the key row's gap and owns the home-indicator clearance. */
  bottomEdge?: boolean;
}

// A button steals focus on pointer-down, which would blur the terminal input before onClick runs.
const keepFocus = (e: MouseEvent) => e.preventDefault();

const ROW_SHAPE =
  "shrink-0 h-12 rounded-[10px] border flex items-center focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500";
const ROW_BUTTON = `${ROW_SHAPE} border-surface-600 bg-surface-800`;

/** A phone terminal's bottom row. Keys go straight into the agent's own prompt: "Type in terminal" opens the
 *  keyboard on the terminal's hidden input, and while it's open the row says so and offers Hide keyboard. */
export function TerminalTypingBar({
  title,
  waiting,
  keyboardOpen,
  disabled,
  secretPrompt,
  onOpen,
  onClose,
  onCompose,
  hasDraft,
  joystick,
  bottomEdge,
}: Props) {
  const label = waiting ? "Reply in terminal" : "Type in terminal";
  // Below these widths Compose's word leaves "Typing in terminal" too little room, so Compose keeps only its icon.
  const iconOnly = joystick
    ? { button: "max-[390px]:w-12 max-[390px]:justify-center max-[390px]:px-0", word: "max-[390px]:sr-only" }
    : { button: "max-[360px]:w-12 max-[360px]:justify-center max-[360px]:px-0", word: "max-[360px]:sr-only" };
  const name =
    `${label}. Opens the keyboard; keys go straight to ${title}` +
    (waiting ? `. ${title} is waiting for your reply` : "");
  return (
    <div
      data-terminal-typing-bar
      data-bottom-edge={bottomEdge || undefined}
      className={`shrink-0 flex items-center gap-2 px-3 pt-2 bg-surface-900 ${bottomEdge ? "pb-[var(--typing-bar-edge-gap)]" : ""}`}
    >
      {keyboardOpen ? (
        <>
          <button
            type="button"
            aria-label="Hide keyboard"
            onClick={onClose}
            onMouseDown={keepFocus}
            className={`${ROW_BUTTON} w-12 justify-center text-text-secondary`}
          >
            <StrokeIcon size={18} strokeWidth="1.75" hidden>
              <polyline points="6 9 12 15 18 9" />
            </StrokeIcon>
          </button>
          <span className="flex-1 min-w-0 flex items-center gap-2 text-[13px] md:text-body text-text-secondary">
            <span aria-hidden="true" className="size-[7px] shrink-0 rounded-full bg-status-waiting" />
            <span className="truncate">Typing in terminal</span>
          </span>
        </>
      ) : (
        <button
          type="button"
          aria-label={name}
          data-waiting={waiting || undefined}
          aria-disabled={disabled || undefined}
          onClick={disabled ? undefined : onOpen}
          onMouseDown={keepFocus}
          className={`${ROW_BUTTON} flex-1 min-w-0 gap-2 px-3.5 text-left text-sm font-medium text-text-primary ${disabled ? "cursor-default opacity-60" : ""}`}
        >
          <StrokeIcon size={19} strokeWidth="1.5" hidden>
            <rect x="3" y="4.5" width="18" height="15" rx="2.5" />
            <path d="M7 10l2.5 2L7 14M12 15h4" />
          </StrokeIcon>
          <span className="truncate">{label}</span>
        </button>
      )}
      {onCompose && !disabled && !secretPrompt && (
        <button
          type="button"
          aria-haspopup="dialog"
          aria-label={hasDraft ? "Compose, draft saved. Tap to continue" : undefined}
          onClick={onCompose}
          onMouseDown={keepFocus}
          className={`${hasDraft ? `${ROW_SHAPE} border-surface-500 bg-surface-700` : ROW_BUTTON} gap-[7px] px-3.5 text-sm font-medium text-text-primary ${iconOnly.button}`}
        >
          <StrokeIcon size={18} strokeWidth="1.75" hidden>
            <path d="M12 3H5a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2v-7" />
            <path d="M18.375 2.625a1 1 0 0 1 3 3l-9.013 9.014a2 2 0 0 1-.853.505l-2.873.84a.5.5 0 0 1-.62-.62l.84-2.873a2 2 0 0 1 .506-.852z" />
          </StrokeIcon>
          <span className={iconOnly.word}>{hasDraft ? "Draft" : "Compose"}</span>
          {hasDraft && <span aria-hidden="true" className="size-[7px] rounded-full bg-status-waiting" />}
        </button>
      )}
      {joystick}
    </div>
  );
}
