import { useLayoutEffect, useRef, useState, type MouseEvent } from "react";
import { StrokeIcon } from "./icons";
import { typedLineDisplay, type TypedLine } from "../lib/typedLine";

interface Props {
  /** The Session's title, as its header shows it. */
  title: string;
  /** The Agent is waiting for a reply: an amber outline and "Reply to", and never a keyboard opened unasked. */
  waiting: boolean;
  keyboardOpen: boolean;
  /** Shown in place of the prompt while the keyboard is open. */
  typed: TypedLine;
  /** Not connected yet: the bar holds its place but a tap does nothing, so nothing is typed into a closed socket. */
  disabled: boolean;
  /** Must focus synchronously: iOS shows the keyboard only for focus moved inside the tap. */
  onOpen: () => void;
  onClose: () => void;
}

// A button steals focus on pointer-down, which would blur the terminal input before onClick runs.
const keepFocus = (e: MouseEvent) => e.preventDefault();

/** On a phone, where typing goes: tapping it opens the keyboard on the terminal's hidden input, and while the
 *  keyboard is open it shows the line being typed. */
export function TerminalTypingBar({ title, waiting, keyboardOpen, typed, disabled, onOpen, onClose }: Props) {
  const text = waiting ? `Reply to ${title}` : `Message ${title}`;
  const line = typedLineDisplay(typed);
  const lineRef = useRef<HTMLSpanElement>(null);
  const [overflowing, setOverflowing] = useState(false);
  useLayoutEffect(() => {
    const el = lineRef.current;
    setOverflowing(!!el && el.scrollWidth > el.clientWidth);
  }, [line, keyboardOpen]);
  return (
    <div data-terminal-typing-bar className="shrink-0 flex items-center gap-2 px-3 pt-2 bg-surface-900">
      <button
        type="button"
        aria-label={waiting ? `${text}. ${title} is waiting for your reply` : text}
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
            <span className="shrink-0">{line}</span>
            <span className="shrink-0 w-[2px] h-4 bg-status-waiting animate-term-cursor-blink" />
          </span>
        ) : (
          <span className="truncate">{text}</span>
        )}
      </button>
      {keyboardOpen && (
        <button
          type="button"
          aria-label="Close keyboard"
          onClick={onClose}
          onMouseDown={keepFocus}
          className="shrink-0 size-11 rounded-[10px] border border-surface-600 bg-surface-900 text-text-secondary flex items-center justify-center focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500"
        >
          <StrokeIcon size={18} strokeWidth="1.75" hidden>
            <polyline points="6 9 12 15 18 9" />
          </StrokeIcon>
        </button>
      )}
    </div>
  );
}
