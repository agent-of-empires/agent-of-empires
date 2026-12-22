/** The message box's rounded frame, in Structured view and in the terminal's Compose. */
export const MESSAGE_FRAME = [
  "group relative flex flex-col gap-2 rounded-xl border border-surface-700 bg-surface-850",
  "shadow-[inset_0_1px_0_rgba(255,255,255,0.02)]",
  "transition-colors duration-150",
].join(" ");

export const MESSAGE_TEXT = "px-4 pt-3 pb-1 leading-6 text-text-primary";

/** The field's own classes; `size` is its text size, which the dictation overlay matches. */
export function messageFieldClass(busy: boolean, size: string): string {
  return [
    "field-sizing-content min-h-[56px] max-h-[200px] resize-none bg-transparent",
    MESSAGE_TEXT,
    size,
    "placeholder:text-text-dim focus:outline-none",
    busy ? "text-transparent!" : "",
  ].join(" ");
}
