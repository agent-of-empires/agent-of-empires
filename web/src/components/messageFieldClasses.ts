/** The message box's rounded frame, in Structured view and in the terminal's Compose. Its border marks the field's
 *  focus, as INPUT's does: the global focus outline leaves textareas out. */
export const MESSAGE_FRAME = [
  "group relative flex flex-col gap-2 rounded-xl border border-surface-700 bg-surface-850",
  "has-[textarea:focus]:border-brand-600",
  "shadow-[inset_0_1px_0_rgba(255,255,255,0.02)]",
  "transition-colors duration-150",
].join(" ");

export const MESSAGE_TEXT = "px-4 pt-3 pb-1 leading-6 text-text-primary";

/** The field's own classes; `size` is its text size, which the dictation overlay matches, and `maxHeight` how tall it
 *  grows before it scrolls. */
export function messageFieldClass(busy: boolean, size: string, maxHeight: string): string {
  return [
    "field-sizing-content min-h-[56px] resize-none bg-transparent",
    maxHeight,
    MESSAGE_TEXT,
    size,
    "placeholder:text-text-dim focus:outline-none",
    busy ? "text-transparent!" : "",
  ].join(" ");
}

/** The message box's Send button, in Structured view and in the terminal's Compose. */
export function sendButtonClass(disabled: boolean, extra = "") {
  return [
    `group/send ${extra}inline-flex items-center justify-center gap-1`,
    "rounded-lg bg-brand-600 px-2.5 py-1.5 text-text-on-brand shadow-sm",
    "pointer-coarse:min-h-11 pointer-coarse:min-w-11",
    "transition-all duration-100",
    disabled ? "cursor-not-allowed opacity-40" : "hover:bg-brand-hover active:scale-[0.98]",
  ].join(" ");
}
