import { Suspense, lazy, useEffect, useEffectEvent, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { ArrowUp, Mic, Square, X } from "lucide-react";
import type { Dictation } from "../hooks/useDictation";
import { useFocusTrap } from "../hooks/useFocusTrap";
import { reportError } from "../lib/toastBus";
import { BAR_MS, barCount, barHeight } from "../lib/waveform";
import { CloseButton, Dialog, Spinner } from "./Dialog";

const SpeechSetup = lazy(() => import("./SpeechSetup").then((m) => ({ default: m.SpeechSetup })));

const FOCUS = "focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand-500";

function Elapsed() {
  const [seconds, setSeconds] = useState(0);
  useEffect(() => {
    const started = Date.now();
    const timer = setInterval(() => setSeconds(Math.floor((Date.now() - started) / 1000)), 250);
    return () => clearInterval(timer);
  }, []);
  return (
    <span aria-hidden className="shrink-0 text-[13px] md:text-meta tabular-nums text-text-secondary">
      {`${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`}
    </span>
  );
}

const STEP = 5;
const BAR = 2.5;

/** The loudness of the last seconds, newest on the right. Silence is a row of dots. */
function Waveform({ levels, still }: { levels: Dictation["levels"]; still: boolean }) {
  const ref = useRef<HTMLCanvasElement>(null);
  useEffect(() => {
    const canvas = ref.current!;
    const paint = canvas.getContext("2d");
    if (!paint) return;
    const calm = matchMedia("(prefers-reduced-motion: reduce)").matches;
    let frame = 0;
    let bars = 0;
    let since = 0;
    const draw = (now: number) => {
      frame = requestAnimationFrame(draw);
      const all = levels.current;
      const have = barCount(all);
      if (have !== bars) {
        // Without motion it moves on twice a second instead of gliding.
        if (calm && have - bars < 500 / BAR_MS) return;
        bars = have;
        since = now;
      }
      const { clientWidth: width, clientHeight: height } = canvas;
      const scale = devicePixelRatio;
      if (canvas.width !== Math.round(width * scale)) canvas.width = Math.round(width * scale);
      if (canvas.height !== Math.round(height * scale)) canvas.height = Math.round(height * scale);
      paint.setTransform(scale, 0, 0, scale, 0, 0);
      paint.clearRect(0, 0, width, height);
      paint.fillStyle = getComputedStyle(canvas).color;
      const glide = calm ? 0 : Math.min(1, (now - since) / BAR_MS) * STEP;
      for (let i = 0; i * STEP < width + STEP; i++) {
        const size = barHeight(all, bars - 1 - i);
        const tall = Math.max(BAR, size * height);
        paint.globalAlpha = size ? 1 : 0.4;
        paint.beginPath();
        paint.roundRect(width - i * STEP - glide, (height - tall) / 2, BAR, tall, BAR / 2);
        paint.fill();
      }
    };
    frame = requestAnimationFrame(draw);
    return () => cancelAnimationFrame(frame);
  }, [levels]);
  return (
    <span
      aria-hidden
      className={`relative h-7 min-w-0 flex-1 text-text-primary transition-opacity ${still ? "opacity-40" : ""}`}
    >
      {/* Out of the flow: its pixel width must not push the row wider. */}
      <canvas ref={ref} className="absolute inset-0 h-full w-full" />
    </span>
  );
}

const ROUND = `inline-flex h-8 w-8 max-md:h-11 max-md:w-11 shrink-0 cursor-pointer items-center justify-center rounded-full ${FOCUS}`;
const QUIET = `${ROUND} text-text-secondary hover:bg-surface-700/50 hover:text-text-primary`;

/**
 * The microphone beside Send. While it listens it takes the whole row: cancel, the waveform, the time, stop, and with
 * `onSend` an arrow in Send's place, which stops and sends once the final text is in the box.
 */
export function DictationControls({
  dictation,
  onSend,
  sendLabel = "Stop and send",
}: {
  dictation: Dictation;
  /** `pressed`: the arrow's label when it was pressed, as what it does can change until the final text is in. */
  onSend?: (pressed: string) => void;
  sendLabel?: string;
}) {
  const { phase, status, silent, levels, final, start, stop, cancel, offered } = dictation;
  const pressed = useRef<string | null>(null);
  const ended = useEffectEvent(() => {
    const label = pressed.current;
    pressed.current = null;
    if (label && final.current) onSend?.(label);
  });
  useEffect(() => {
    // The final text arrives long after the press, and a render before the box may be sent.
    // eslint-disable-next-line react-you-might-not-need-an-effect/no-event-handler
    if (phase === "idle") ended();
  }, [phase]);
  useEffect(
    () => () => {
      if (pressed.current) reportError("Dictated message not sent: it ended before the last words were in.");
    },
    [],
  );
  const root = useRef<HTMLDivElement>(null);
  const inside = useRef(false);
  // Its buttons change places; a keyboard user stays on the main one.
  useEffect(() => {
    if (!root.current) inside.current = false;
    else if (inside.current && !root.current.contains(document.activeElement))
      root.current.querySelector<HTMLElement>("[data-main]")?.focus();
  }, [phase]);
  if (!offered && phase === "idle") return null;
  return (
    <div
      ref={root}
      className={`flex items-center gap-2 ${phase === "idle" ? "" : "min-w-0 flex-1"}`}
      // A tap leaves the focus, and so a phone's keyboard, where it was.
      onMouseDown={(e) => e.preventDefault()}
      onFocus={() => (inside.current = true)}
      onKeyDown={(e) => {
        if (e.key !== "Escape" || phase === "idle") return;
        e.preventDefault();
        e.stopPropagation();
        cancel();
      }}
      onBlur={(e) => {
        if (e.relatedTarget) inside.current = false;
      }}
    >
      <span role="status" className="sr-only">
        {status}
      </span>
      {phase === "idle" ? (
        <button type="button" data-main aria-label="Dictate" title="Dictate" onClick={() => start()} className={QUIET}>
          <Mic className="h-[18px] w-[18px] max-md:h-[22px] max-md:w-[22px]" strokeWidth={1.75} aria-hidden />
        </button>
      ) : (
        <>
          <button type="button" aria-label="Cancel dictation" title="Cancel" onClick={cancel} className={QUIET}>
            <X className="h-4 w-4 max-md:h-5 max-md:w-5" aria-hidden />
          </button>
          {silent && phase !== "finishing" ? (
            <span role="alert" className="min-w-0 flex-1 text-[13px] md:text-body text-status-warning-text">
              No sound yet. Is the right microphone on?
            </span>
          ) : (
            <Waveform levels={levels} still={phase !== "listening"} />
          )}
          {phase === "listening" ? (
            <>
              <Elapsed />
              <button
                type="button"
                data-main
                aria-label="Stop dictating"
                title="Stop"
                onClick={stop}
                className={`${ROUND} bg-status-error/15 text-status-error-text`}
              >
                <Square className="h-3 w-3 max-md:h-3.5 max-md:w-3.5 fill-current" aria-hidden />
              </button>
              {onSend && (
                <button
                  type="button"
                  aria-label={sendLabel}
                  title={sendLabel}
                  onClick={() => {
                    pressed.current = sendLabel;
                    stop();
                  }}
                  className={`${ROUND} bg-brand-600 text-text-on-brand hover:bg-brand-hover`}
                >
                  <ArrowUp className="h-4 w-4 max-md:h-5 max-md:w-5" aria-hidden />
                </button>
              )}
            </>
          ) : (
            <span data-main tabIndex={-1} className={ROUND}>
              <Spinner />
            </span>
          )}
        </>
      )}
    </div>
  );
}

/**
 * Lies over a text box in the same type and shows its text while dictation writes it, which a text box cannot do: the
 * words that may still change are lighter. The box keeps the text and the focus, with its own letters transparent.
 */
export function DictationText({ dictation: { busy, text }, className }: { dictation: Dictation; className: string }) {
  const ref = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    if (ref.current) ref.current.scrollTop = ref.current.scrollHeight;
  }, [text]);
  if (!busy || !text) return null;
  return (
    <div
      ref={ref}
      aria-hidden
      className={`pointer-events-none absolute inset-0 overflow-hidden whitespace-pre-wrap wrap-break-word ${className}`}
    >
      {text.before}
      {[...text.draft.matchAll(/\S+\s*/g)].map(({ 0: word, index }, i) => (
        <span
          key={i}
          className={`animate-fade-in transition-colors duration-150 ${index < text.settled ? "" : "text-text-dim"}`}
        >
          {word}
        </span>
      ))}
      {text.after}
    </div>
  );
}

/** What went wrong, over the row of the button, and the setup form while no Speech server is connected. */
export function DictationNotices({ dictation }: { dictation: Dictation }) {
  const { problem, setupOpen, retry, closeSetup } = dictation;
  return (
    <>
      {problem && (
        <p role="alert" className="flex items-center gap-3 text-sm md:text-body text-status-error-text">
          <span className="min-w-0 max-md:flex-1">{problem.text}</span>
          {problem.retry && (
            <button
              type="button"
              onClick={retry}
              onMouseDown={(e) => e.preventDefault()}
              className={`shrink-0 cursor-pointer rounded font-medium underline max-md:min-h-11 ${FOCUS}`}
            >
              Try again
            </button>
          )}
        </p>
      )}
      {setupOpen && <SetupDialog onClose={closeSetup} />}
    </>
  );
}

function SetupDialog({ onClose }: { onClose: (connected: boolean) => void }) {
  const root = useRef<HTMLDivElement>(null);
  useFocusTrap(() => root.current, { restoreFocus: true });
  useEffect(() => root.current?.focus(), []);
  return createPortal(
    // React hands a portal's keys to the sheet that opened it, where Escape closes and Ctrl+Enter sends.
    <div
      onKeyDown={(e) => {
        e.stopPropagation();
        if (e.key === "Escape") onClose(false);
      }}
    >
      <Dialog
        id="speech-setup"
        title="Set up dictation"
        describedBy={false}
        panelClassName="md:w-[520px] md:max-h-[90vh]"
        rootRef={root}
        rootTabIndex={-1}
        answersEscape
        noBareShortcuts
        dismissOn="mousedown"
        onDismiss={() => onClose(false)}
        headerEnd={<CloseButton onClick={() => onClose(false)} />}
      >
        <Suspense fallback={<Spinner />}>
          <SpeechSetup onConnected={() => onClose(true)} />
        </Suspense>
      </Dialog>
    </div>,
    document.body,
  );
}
