import { useEffect, useEffectEvent, useImperativeHandle, useRef, useState, type Ref } from "react";
import type { Dictation } from "../../hooks/useDictation";
import type { PageStrip } from "../../lib/pluginBridge";
import { CloseButton } from "../Dialog";
import { DictationControls, DictationNotices } from "../Dictation";

export interface PageDictationRow {
  /** Undefined until the page has said where. */
  place: (strip: PageStrip | null | undefined) => void;
}

/** What the row needs with some waveform still in it. */
const MIN_WIDTH = 240;
const MIN_HEIGHT = 28;

/**
 * The dictation row of a plugin page, drawn over its frame: on the strip the page keeps free in its field, else at the
 * frame's bottom, and with a surface of its own, so that a page cannot hide a recording.
 */
export function PageDictation({
  ref,
  cancels,
  dictation,
  onSend,
  onDismiss,
  focusFrame,
  keyboardTop,
}: {
  ref: Ref<PageDictationRow>;
  cancels: number;
  dictation: Dictation;
  onSend?: () => void;
  onDismiss: () => void;
  focusFrame: () => void;
  /** Where the frame ends while an on-screen keyboard is open. */
  keyboardTop: string | undefined;
}) {
  // As large as the frame, which a keyboard, the split or the window can make smaller than the page last knew.
  const over = useRef<HTMLDivElement>(null);
  const [frame, setFrame] = useState({ width: 0, height: 0 });
  useEffect(() => {
    // It can still report once after the row is gone, when the ref is empty.
    const box = over.current!;
    const observer = new ResizeObserver(() => setFrame({ width: box.clientWidth, height: box.clientHeight }));
    observer.observe(box);
    return () => observer.disconnect();
  }, []);
  const [named, setNamed] = useState<PageStrip | null>();
  useImperativeHandle(ref, () => ({ place: setNamed }), []);
  const strip =
    named &&
    named.width >= MIN_WIDTH &&
    named.height >= MIN_HEIGHT &&
    named.x >= 0 &&
    named.y >= 0 &&
    named.x + named.width <= frame.width + 1 &&
    named.y + named.height <= frame.height + 1
      ? named
      : null;

  const { busy, problem } = dictation;
  const shown = busy || !!problem;
  const inside = useRef(false);
  const keepFocus = useEffectEvent(() => {
    if (!inside.current || document.activeElement !== document.body) return;
    // The focused button went: a keyboard user goes on at the row's next one, else in the page.
    if (shown) return over.current!.querySelector<HTMLElement>(busy ? "[data-main]" : "button")?.focus();
    inside.current = false;
    focusFrame();
  });
  useEffect(() => keepFocus(), [busy, problem]);
  return (
    <div
      ref={over}
      className="pointer-events-none absolute inset-x-0 top-0 z-10 overflow-hidden"
      style={{ bottom: keyboardTop ?? 0 }}
    >
      <div
        data-testid="plugin-page-dictation"
        // A tap leaves the focus, and so a phone's keyboard, in the page's field.
        onMouseDown={(e) => e.preventDefault()}
        onFocus={() => (inside.current = true)}
        onBlur={(e) => {
          if (e.relatedTarget && !e.currentTarget.contains(e.relatedTarget)) inside.current = false;
        }}
        // What went wrong may need more lines than the strip has: it grows upward.
        style={
          strip
            ? {
                left: strip.x,
                top: strip.y + strip.height,
                width: strip.width,
                minHeight: strip.height,
                maxHeight: strip.y + strip.height,
              }
            : { paddingBottom: keyboardTop ? undefined : "calc(6px + var(--safe-area-bottom))" }
        }
        className={`absolute flex items-center gap-2 bg-surface-850 ${
          shown ? "pointer-events-auto" : "invisible"
        } ${strip ? "-translate-y-full overflow-y-auto rounded-lg" : "inset-x-0 bottom-0 border-t border-surface-700 px-3 py-1.5"} ${
          // Most pages name their strip at once: no flash at the bottom before.
          shown && named === undefined
            ? "animate-[fade-in_150ms_ease-out_200ms_backwards] motion-reduce:animate-none"
            : ""
        }`}
      >
        {/* The page has the microphone's button. */}
        <DictationControls key={cancels} dictation={{ ...dictation, offered: false }} onSend={onSend} />
        {problem && (
          <>
            <div className="min-w-0 flex-1 px-2">
              <DictationNotices dictation={{ ...dictation, setupOpen: false }} />
            </div>
            {/* On a strip the row fits tightly and scrolls: room for Close's tap area, which it would clip. */}
            <div className={`flex shrink-0 items-center ${strip ? "max-md:min-h-11 max-md:pr-0.5" : ""}`}>
              <CloseButton onClick={onDismiss} />
            </div>
          </>
        )}
      </div>
    </div>
  );
}
