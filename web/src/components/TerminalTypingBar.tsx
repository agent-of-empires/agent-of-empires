import type { MouseEvent } from "react";
import { StrokeIcon } from "./icons";

interface Props {
  /** The Session's title, as its header shows it. */
  title: string;
  /** The Agent is waiting for a reply: an amber outline and "Reply to", and never a keyboard opened unasked. */
  waiting: boolean;
  keyboardOpen: boolean;
  /** Not connected yet: the bar holds its place but a tap does nothing, so nothing is typed into a closed socket. */
  disabled: boolean;
  /** Must focus synchronously: iOS shows the keyboard only for focus moved inside the tap. */
  onOpen: () => void;
  onClose: () => void;
}

// A button steals focus on pointer-down, which would blur the terminal input before onClick runs.
const keepFocus = (e: MouseEvent) => e.preventDefault();

/** On a phone, where typing goes: tapping it opens the keyboard on the terminal's hidden input. The typed text
 *  shows in the terminal, which echoes and edits it, so the bar keeps its fixed prompt. */
export function TerminalTypingBar({ title, waiting, keyboardOpen, disabled, onOpen, onClose }: Props) {
  const text = waiting ? `Reply to ${title}` : `Message ${title}`;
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
          waiting
            ? "border-status-waiting bg-status-waiting/6 text-text-primary"
            : "border-surface-600 bg-surface-900 text-text-dim"
        }`}
      >
        <span aria-hidden="true" className="text-brand-400">
          {"❯"}
        </span>
        <span className="truncate">{text}</span>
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
