import { useEffect, useLayoutEffect, useRef, type KeyboardEvent, type RefCallback } from "react";
import { CloseKeyboardButton } from "./TerminalTypingBar";

interface Props {
  /** The Session's title, as its header shows it. */
  title: string;
  /** The Agent is waiting for a reply: an amber outline and "Reply to". */
  waiting: boolean;
  keyboardOpen: boolean;
  /** The pane is at a password prompt: a password field, with nothing autocorrected or learned. */
  secret: boolean;
  value: string;
  onChange: (value: string) => void;
  /** Return: the text and Enter, or Enter alone on an empty field. Returns whether it was sent. */
  onSend: (text: string) => boolean;
  /** Keys that act on the pane rather than the text: Tab on an empty field, Shift+Tab, Esc. */
  onKey: (data: string) => void;
  /** Takes a plain Tab instead of the pane when it returns true, as Take control does during a blocked key's hold. */
  onTabEscape?: () => boolean;
  /** A character typed while the key row's Ctrl is latched; returns true when it went as a chord instead. */
  onCtrlChord: (char: string) => boolean;
  fieldRef: RefCallback<HTMLTextAreaElement | HTMLInputElement>;
  onFocusChange: (focused: boolean) => void;
  onClose: () => void;
  /** No key row below: the bar keeps the row's gap and owns the home-indicator clearance. */
  bottomEdge?: boolean;
}

/** On a phone, the agent pane's text field: text stays here until Return sends it. */
export function TerminalTypingField({
  title,
  waiting,
  keyboardOpen,
  secret,
  value,
  onChange,
  onSend,
  onKey,
  onTabEscape,
  onCtrlChord,
  fieldRef,
  onFocusChange,
  onClose,
  bottomEdge,
}: Props) {
  const elRef = useRef<HTMLTextAreaElement | HTMLInputElement | null>(null);
  const focusedRef = useRef(false);
  const shiftEnterRef = useRef(false);
  const latest = useRef({ value, onSend, onCtrlChord });
  useLayoutEffect(() => {
    latest.current = { value, onSend, onCtrlChord };
  });
  const setRef = (el: HTMLTextAreaElement | HTMLInputElement | null) => {
    elRef.current = el;
    fieldRef(el);
  };
  // Swapping to or from the password field replaces the element; focus follows so the keyboard stays up.
  useLayoutEffect(() => {
    if (focusedRef.current && document.activeElement !== elRef.current) elRef.current?.focus();
  }, [secret]);
  // Soft keyboards report Return and characters through beforeinput, often with no keydown to go by.
  useEffect(() => {
    const el = elRef.current;
    if (!el) return;
    const onBeforeInput = (ev: InputEvent) => {
      if (ev.inputType === "insertLineBreak" || ev.inputType === "insertParagraph") {
        if (shiftEnterRef.current) return;
        ev.preventDefault();
        latest.current.onSend(latest.current.value);
      } else if (ev.inputType === "insertText" && ev.data?.length === 1 && latest.current.onCtrlChord(ev.data)) {
        ev.preventDefault();
      }
    };
    el.addEventListener("beforeinput", onBeforeInput as EventListener);
    return () => el.removeEventListener("beforeinput", onBeforeInput as EventListener);
  }, [secret]);

  const onKeyDown = (e: KeyboardEvent<HTMLTextAreaElement | HTMLInputElement>) => {
    if (e.nativeEvent.isComposing) return;
    const chord = e.altKey || e.ctrlKey || e.metaKey;
    if (e.key === "Enter") {
      shiftEnterRef.current = e.shiftKey && !secret;
      if (shiftEnterRef.current || chord) return;
      e.preventDefault();
      onSend(value);
    } else if (e.key === "Tab" && !chord) {
      // With text in the field the agent's prompt doesn't hold it, so a Tab there would act on something else.
      e.preventDefault();
      if (!e.shiftKey && onTabEscape?.()) return;
      if (e.shiftKey) onKey("\x1b[Z");
      else if (!value) onKey("\t");
    } else if (e.key === "Escape" && !chord && !e.shiftKey) {
      e.preventDefault();
      onKey("\x1b");
    }
  };

  const text = waiting ? `Reply to ${title}` : `Message ${title}`;
  const name = waiting ? `${text}. ${title} is waiting for your reply` : text;
  const common = {
    ref: setRef,
    "aria-label": secret ? `Password for ${title}` : name,
    "data-terminal-typing-field": "",
    placeholder: secret ? "Password" : text,
    enterKeyHint: "send" as const,
    value,
    onChange: (e: { target: { value: string } }) => onChange(e.target.value),
    onKeyDown,
    onFocus: () => {
      focusedRef.current = true;
      onFocusChange(true);
    },
    onBlur: () => {
      focusedRef.current = false;
      onFocusChange(false);
    },
  };
  // 16px keeps iOS from zooming in on focus.
  const fieldClass =
    "flex-1 min-w-0 h-full bg-transparent font-mono text-[16px] text-text-primary placeholder:text-text-dim outline-none";
  return (
    <div
      data-terminal-typing-bar
      data-bottom-edge={bottomEdge || undefined}
      className={`shrink-0 flex items-center gap-2 px-3 pt-2 bg-surface-900 ${bottomEdge ? "pb-[var(--typing-bar-edge-gap)]" : ""}`}
    >
      <label
        data-waiting={waiting || undefined}
        className={`flex-1 min-w-0 h-11 px-3 flex items-center gap-2 rounded-[10px] border cursor-text focus-within:ring-2 focus-within:ring-brand-500 ${
          keyboardOpen || waiting ? "border-status-waiting bg-status-waiting/6" : "border-surface-600 bg-surface-900"
        }`}
      >
        <span aria-hidden="true" className="font-mono text-[13px] text-brand-400">
          {"❯"}
        </span>
        {secret ? (
          <input
            {...common}
            className={fieldClass}
            type="password"
            autoComplete="off"
            autoCapitalize="off"
            autoCorrect="off"
            spellCheck={false}
          />
        ) : (
          <textarea {...common} rows={1} className={`${fieldClass} resize-none py-[10px] leading-6`} />
        )}
      </label>
      {keyboardOpen && <CloseKeyboardButton onClose={onClose} />}
    </div>
  );
}
