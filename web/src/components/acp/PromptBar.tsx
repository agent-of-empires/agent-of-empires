import { useEffect, useLayoutEffect, useRef, useState, type KeyboardEvent, type RefObject } from "react";
import { useAuiState, type ThreadMessage } from "@assistant-ui/react";
import { ArrowUp, ChevronDown } from "lucide-react";

import { isDiffCommentsCardPayload, parseDiffCommentsSentinel } from "../diff/comments/buildPrompt";
import { TRANSCRIPT_COLUMN } from "./transcriptColumn";

// Heights, set on the conversation: --acp-prompt-line of the closed bar, --acp-prompt-bar of the bar while one shows.
/** Paging and keyboard focus leave out what the bar covers, or will cover. */
export const PROMPT_BAR_CLEARANCE =
  "[--acp-prompt-line:2rem] pointer-coarse:[--acp-prompt-line:2.75rem] scroll-pt-[max(var(--acp-prompt-bar,0px),var(--acp-prompt-line))]";
/** For a heading that sticks to the same edge: right below the closed bar. */
export const BELOW_PROMPT_BAR = "top-[min(var(--acp-prompt-bar,0px),var(--acp-prompt-line,0px))]";
/** For the bar's buttons, which lie in that clearance: focus would scroll the conversation to get them out of it. */
const STAYS_ON_FOCUS = "-scroll-mt-(--acp-prompt-bar) scroll-mb-(--acp-prompt-bar)";

/** The message at an edge, and whether all of it is above. */
interface TopMessage {
  id: string;
  passed: boolean;
}

function messageAt(edge: number, viewport: HTMLElement): TopMessage | null {
  const messages = viewport.querySelectorAll<HTMLElement>("[data-message-id]");
  let low = 0;
  let high = messages.length;
  while (low < high) {
    const middle = (low + high) >> 1;
    if (messages[middle]!.getBoundingClientRect().top <= edge) low = middle + 1;
    else high = middle;
  }
  const at = messages[low - 1];
  return at ? { id: at.dataset.messageId!, passed: at.getBoundingClientRect().bottom <= edge } : null;
}

/** Whether the agent works on a message: not on one that was never sent, nor on an answer to its own question. */
function isPrompt(message: ThreadMessage | undefined): boolean {
  return message?.role === "user" && !message.metadata.custom.notSent && !message.metadata.custom.elicitationAnswers;
}

function promptText({ content, metadata }: ThreadMessage): string {
  const text = content.flatMap((part) => (part.type === "text" ? [part.text] : [])).join("\n\n");
  const review = metadata.custom.diffComments ?? parseDiffCommentsSentinel(text);
  // The text of a diff review also has every snippet in it.
  if (isDiffCommentsCardPayload(review)) {
    const comments = review.comments.map((comment) => `${comment.filePath}: ${comment.body}`);
    return [review.intro, ...comments, review.outro].filter(Boolean).join("\n\n");
  }
  if (text.trim()) return text.trim();
  return content.flatMap((part) => ("filename" in part ? [part.filename ?? "attachment"] : [])).join(", ");
}

/**
 * The prompt of the Turn at the top edge, while that prompt itself is above it. It sticks to that edge and takes no
 * height, so the conversation never moves for it.
 */
export function PromptBar({
  viewportRef,
  contentRef,
}: {
  viewportRef: RefObject<HTMLElement | null>;
  contentRef: RefObject<HTMLElement | null>;
}) {
  const stripRef = useRef<HTMLDivElement>(null);
  const [top, setTop] = useState<TopMessage | null>(null);
  const [room, setRoom] = useState(0);
  useEffect(() => {
    const viewport = viewportRef.current;
    const content = contentRef.current;
    const strip = stripRef.current;
    if (!viewport || !content || !strip) return;
    const update = () => {
      // Under an open file nothing has a size.
      if (viewport.clientHeight === 0) return;
      setRoom(viewport.clientHeight);
      const next = messageAt(strip.getBoundingClientRect().bottom, viewport);
      setTop((now) => (now?.id === next?.id && now?.passed === next?.passed ? now : next));
    };
    viewport.addEventListener("scroll", update, { passive: true });
    // It reports once right away too.
    const resized = new ResizeObserver(update);
    resized.observe(content);
    resized.observe(viewport);
    return () => {
      viewport.removeEventListener("scroll", update);
      resized.disconnect();
    };
  }, [viewportRef, contentRef]);
  const prompt = useAuiState(({ thread: { messages } }) => {
    let i = top ? messages.findLastIndex((m) => m.id === top.id) : -1;
    if (!top?.passed && isPrompt(messages[i])) return null;
    while (i >= 0 && !isPrompt(messages[i])) i--;
    return messages[i] ?? null;
  });
  const text = prompt ? promptText(prompt) : "";
  const goToPrompt = () => {
    const viewport = viewportRef.current;
    const message = prompt && viewport?.querySelector(`[data-message-id="${CSS.escape(prompt.id)}"]`);
    if (!viewport || !message) return;
    // Not scrollIntoView, which moves the page around the viewport as well.
    viewport.scrollTop += message.getBoundingClientRect().top - viewport.getBoundingClientRect().top - 8;
  };
  return (
    // What the closed bar covers, also while no bar shows. Its margin takes the height back. Cards that stack their own
    // parts higher isolate them, or those would lie over the bar.
    <div
      ref={stripRef}
      className="pointer-events-none sticky top-0 z-[5] -mb-(--acp-prompt-line) h-(--acp-prompt-line)"
    >
      {prompt && text && (
        <PromptLine key={prompt.id} text={text} room={room} viewportRef={viewportRef} onGo={goToPrompt} />
      )}
    </div>
  );
}

// The area to press is wider than the icon, so that on a phone it is 44px both ways.
const ICON = `${STAYS_ON_FOCUS} flex h-(--acp-prompt-line) w-6 shrink-0 cursor-pointer items-center justify-center text-text-dim hover:text-text-primary before:absolute before:top-0 before:h-(--acp-prompt-line)`;

function PromptLine({
  text,
  room,
  viewportRef,
  onGo,
}: {
  text: string;
  /** The conversation's height; an opened prompt takes at most half. */
  room: number;
  viewportRef: RefObject<HTMLElement | null>;
  onGo: () => void;
}) {
  const [open, setOpen] = useState(false);
  const barRef = useRef<HTMLElement>(null);
  const toggleRef = useRef<HTMLButtonElement>(null);
  useLayoutEffect(() => {
    const bar = barRef.current;
    const viewport = viewportRef.current;
    if (!bar || !viewport) return;
    const resized = new ResizeObserver(([entry]) =>
      viewport.style.setProperty("--acp-prompt-bar", `${entry!.contentRect.height}px`),
    );
    resized.observe(bar);
    return () => {
      resized.disconnect();
      viewport.style.removeProperty("--acp-prompt-bar");
      // Going to the prompt, or scrolling there, takes the bar away with the focus it holds.
      if (bar.contains(document.activeElement)) queueMicrotask(() => viewport.focus({ preventScroll: true }));
    };
  }, [viewportRef]);
  const onKeyDown = (e: KeyboardEvent) => {
    if (e.key !== "Escape" || !open) return;
    setOpen(false);
    toggleRef.current?.focus();
  };
  return (
    <section
      ref={barRef}
      aria-label="Prompt"
      data-testid="acp-prompt-bar"
      data-owns-escape={open ? "open" : undefined}
      onKeyDown={onKeyDown}
      // Out of the way of a text selection: dragged onto the bar, it would take in all text from there on.
      className={`pointer-events-auto group-active/pane:not-active:pointer-events-none border-b border-surface-700/45 bg-surface-900 ${open ? "shadow-md" : ""}`}
    >
      <div className={`${TRANSCRIPT_COLUMN} relative flex gap-2 px-4 text-meta`}>
        <button
          ref={toggleRef}
          type="button"
          aria-expanded={open}
          aria-label="Show the whole prompt"
          title={open ? "Show one line" : "Show the whole prompt"}
          onClick={() => setOpen(!open)}
          // Closed, a press anywhere on the line opens it.
          className={`${ICON} -ml-1 before:left-0 ${open ? "before:w-11" : "before:right-0"}`}
        >
          <ChevronDown className={`size-4 ${open ? "rotate-180" : ""}`} aria-hidden />
        </button>
        <p
          tabIndex={open ? 0 : undefined}
          // Not STAYS_ON_FOCUS: with a margin below too, focus would scroll the text to its end.
          className={`min-w-0 flex-1 py-1.5 pointer-coarse:py-3 ${
            open
              ? "-scroll-mt-(--acp-prompt-bar) overflow-y-auto whitespace-pre-wrap break-words text-(length:--acp-conversation-font-size) leading-normal text-text-primary"
              : "truncate text-text-secondary"
          }`}
          style={open ? { maxHeight: room / 2 } : undefined}
        >
          {/* No more than one line can show: a prompt may hold a whole file. */}
          {open ? text : text.slice(0, 400).split("\n", 1)[0]}
        </p>
        <button
          type="button"
          aria-label="Go to this prompt"
          title="Go to this prompt"
          onClick={onGo}
          className={`${ICON} -mr-1 before:right-0 before:w-11`}
        >
          <ArrowUp className="size-4" aria-hidden />
        </button>
      </div>
    </section>
  );
}
