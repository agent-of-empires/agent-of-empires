// The terminal debug overlay's input trace for diagnosing soft-keyboard, IME, and dictation event streams on a device.

const MAX_ENTRIES = 200;
const VALUE_TAIL = 24;
const TRACED_EVENTS = [
  "keydown",
  "beforeinput",
  "input",
  "compositionstart",
  "compositionupdate",
  "compositionend",
  "paste",
] as const;

/** Each recorder's input; an input without one is not recorded. */
const traces = new Map<(e: Event) => void, HTMLTextAreaElement>();
/** Inputs that still held text when their trace began. A correction or recomposition can bring that text back in any
 *  entry, so theirs show no text until the input is reset. */
const withheld = new WeakSet<HTMLTextAreaElement>();
let entries: string[] = [];
const listeners = new Set<() => void>();

const show = (s: string | null | undefined, hide = false) => (s == null ? "-" : hide ? "…" : JSON.stringify(s));

function push(line: string) {
  entries = [...entries.slice(-(MAX_ENTRIES - 1)), `${performance.now().toFixed(0)} ${line}`];
  for (const notify of listeners) notify();
}

/** Whether a hidden input holds more than the line breaks it is reset to. */
const holdsText = (ta: HTMLTextAreaElement) => /[^\n]/.test(ta.value);

function formatEvent(label: string, e: Event): string {
  const ta = e.target as HTMLTextAreaElement;
  const hide = withheld.has(ta);
  const parts = [label, e.type];
  if (e instanceof InputEvent) parts.push(e.inputType, show(e.data, hide), e.isComposing ? "comp" : "");
  else if (e instanceof KeyboardEvent) parts.push(show(e.key), e.isComposing ? "comp" : "");
  else if (e instanceof CompositionEvent) parts.push(show(e.data, hide));
  const value = ta.value;
  const tail = value.length > VALUE_TAIL ? `…${value.slice(-VALUE_TAIL)}` : value;
  parts.push(`sel=${ta.selectionStart},${ta.selectionEnd}/${value.length}`, `v=${show(tail, hide)}`);
  return parts.filter(Boolean).join(" ");
}

/** Records the events on `ta`, in the capture phase so they are seen before any handler edits the value. */
export function traceInputEvents(ta: HTMLTextAreaElement, label: string): () => void {
  if (holdsText(ta)) withheld.add(ta);
  const record = (e: Event) => push(formatEvent(label, e));
  traces.set(record, ta);
  for (const type of TRACED_EVENTS) ta.addEventListener(type, record, true);
  return () => {
    traces.delete(record);
    for (const type of TRACED_EVENTS) ta.removeEventListener(type, record, true);
  };
}

/** Records what a hidden input sent to the pane; a no-op while that input is not traced. */
export function traceSent(ta: HTMLTextAreaElement, label: string, deleted: number, inserted: string) {
  if ([...traces.values()].includes(ta)) push(`${label} SEND del=${deleted} ${show(inserted, withheld.has(ta))}`);
}

/** The input dropped its text, so its entries may show text again. */
export function traceReset(ta: HTMLTextAreaElement) {
  withheld.delete(ta);
}

export function subscribeInputTrace(notify: () => void) {
  listeners.add(notify);
  return () => {
    listeners.delete(notify);
  };
}

export const inputTraceSnapshot = () => entries;
