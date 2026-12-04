import { useLayoutEffect, useRef, useState, type MouseEvent } from "react";
import { StrokeIcon } from "./icons";
import { typedLineDisplay, type TypedLine } from "../lib/typedLine";

interface Props {
  /** The Session's title, as its header shows it. */
  title: string;
  /** The Agent is waiting for a reply: an amber outline and "Reply to", and never a keyboard opened unasked. */
  waiting: boolean;
  keyboardOpen: boolean;
  /** Shown in place of the prompt while the keyboard is open; masked at a password prompt. */
  typed: TypedLine;
  /** Not connected yet: the bar holds its place but a tap does nothing, so nothing is typed into a closed socket. */
  disabled: boolean;
  /** Must focus synchronously: iOS shows the keyboard only for focus moved inside the tap. */
  onOpen: () => void;
  onClose: () => void;
  /** Opens the compose sheet; omitted where the key row already has a Compose key. */
  onCompose?: () => void;
  /** No key row below: the bar keeps the row's gap and owns the home-indicator clearance. */
  bottomEdge?: boolean;
}

// A button steals focus on pointer-down, which would blur the terminal input before onClick runs.
const keepFocus = (e: MouseEvent) => e.preventDefault();

const SIDE_BUTTON =
  "shrink-0 size-11 rounded-[10px] border border-surface-600 bg-surface-900 flex items-center justify-center focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500";

/** On a phone, where typing goes: tapping it opens the keyboard on the terminal's hidden input, and while the
 *  keyboard is open it shows the line being typed. */
export function TerminalTypingBar({
  title,
  waiting,
  keyboardOpen,
  typed,
  disabled,
  onOpen,
  onClose,
  onCompose,
  bottomEdge,
}: Props) {
  const text = waiting ? `Reply to ${title}` : `Message ${title}`;
  const name =
    (waiting ? `${text}. ${title} is waiting for your reply` : text) +
    (typed.masked ? ". Typing is hidden at a password prompt" : "");
  const line = typed.masked ? "Hidden while a password is typed" : typedLineDisplay(typed);
  const lineRef = useRef<HTMLSpanElement>(null);
  const contentRef = useRef<HTMLSpanElement>(null);
  const [overflowing, setOverflowing] = useState(false);
  // The content's own width, not scrollWidth: once the end is aligned the overflow is on the unscrollable start
  // side. Remeasured when the bar's width changes too, as a phone rotation does with the same line.
  useLayoutEffect(() => {
    const el = lineRef.current;
    const content = contentRef.current;
    if (!el || !content) return setOverflowing(false);
    const measure = () => setOverflowing(content.offsetWidth > el.clientWidth);
    measure();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(measure);
    observer.observe(el);
    return () => observer.disconnect();
  }, [line, keyboardOpen]);
  return (
    <div
      data-terminal-typing-bar
      data-bottom-edge={bottomEdge || undefined}
      className={`shrink-0 flex items-center gap-2 px-3 pt-2 bg-surface-900 ${bottomEdge ? "pb-[calc(env(safe-area-inset-bottom)+0.375rem)]" : ""}`}
    >
      <button
        type="button"
        aria-label={name}
        data-waiting={waiting || undefined}
        aria-disabled={disabled || undefined}
        onClick={disabled ? undefined : onOpen}
        onMouseDown={keepFocus}
        className={`flex-1 min-w-0 h-11 px-3 flex items-center gap-2 rounded-[10px] border font-mono text-[13px] text-left ${disabled ? "cursor-default opacity-60" : "cursor-text"} focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500 ${
          keyboardOpen || waiting
            ? "border-status-waiting bg-status-waiting/6 text-text-primary"
            : "border-surface-600 bg-surface-900 text-text-dim"
        }`}
      >
        <span aria-hidden="true" className="text-brand-400">
          {"❯"}
        </span>
        {keyboardOpen ? (
          // The focused hidden input already reads each keystroke, so this copy stays out of the name.
          <span
            ref={lineRef}
            aria-hidden="true"
            data-testid="terminal-typing-line"
            // Once the line overflows, its end stays in view and the start fades out.
            className={`flex-1 min-w-0 flex items-center overflow-hidden whitespace-pre ${
              overflowing ? "justify-end [mask-image:linear-gradient(to_right,transparent,black_1.5rem)]" : ""
            }`}
          >
            <span ref={contentRef} className="shrink-0 flex items-center">
              <span className={typed.masked ? "italic text-text-dim" : ""}>{line}</span>
              <span className="w-[2px] h-4 bg-status-waiting animate-term-cursor-blink" />
            </span>
          </span>
        ) : (
          <span className="truncate">{text}</span>
        )}
      </button>
      {/* The sheet's autocorrecting textarea would show and learn a password, so it is not offered at one. */}
      {onCompose && !disabled && !typed.masked && (
        <button
          type="button"
          aria-label="Compose"
          onClick={onCompose}
          onMouseDown={keepFocus}
          className={`${SIDE_BUTTON} text-brand-400`}
        >
          <StrokeIcon size={18} strokeWidth="1.75" hidden>
            <path d="M12 20h9" />
            <path d="M16.5 3.5a2.1 2.1 0 0 1 3 3L7 19l-4 1 1-4Z" />
          </StrokeIcon>
        </button>
      )}
      {keyboardOpen && (
        <button
          type="button"
          aria-label="Close keyboard"
          onClick={onClose}
          onMouseDown={keepFocus}
          className={`${SIDE_BUTTON} text-text-secondary`}
        >
          <StrokeIcon size={18} strokeWidth="1.75" hidden>
            <polyline points="6 9 12 15 18 9" />
          </StrokeIcon>
        </button>
      )}
    </div>
  );
}
